package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	bolt "go.etcd.io/bbolt"
)

var hostedBucket = []byte("hosted-tasks-v1")

// hostedRetention is how long a hosted request stays in the registry, like its signed transaction.
const hostedRetention = 48 * time.Hour

// hostedCapacity bounds the requests kept across all accounts.
const hostedCapacity = 50_000

// maxPromptBytes is the largest prompt or decision state accepted before its tokens are counted.
const maxPromptBytes = 1 << 20

var errUnknownRequest = errors.New("unknown request ID")

type account struct {
	ID             string `json:"id"`
	Network        string `json:"network"`
	TokenHash      string `json:"token_sha256"`
	FundingAddress string `json:"funding_address"`
	// Limit per request the operator set, if any.
	MaxRequest uint64 `json:"max_request_sompi,omitempty"`
	MaxDaily   uint64 `json:"max_daily_sompi"`
	Disabled   bool   `json:"disabled"`
	// Set for a deposit account: the funds sit at an address only this user key can withdraw
	// from, and the service key can spend them on inference requests only.
	UserPubkey string `json:"user_pubkey,omitempty"`
	// The service key of that deposit, and the time of the last signed request for it.
	ServicePubkey string `json:"service_pubkey,omitempty"`
	// Version of the deposit script.
	ScriptVersion int   `json:"script_version,omitempty"`
	AuthTime      int64 `json:"auth_time,omitempty"`
}

type askInput struct {
	Key      string         `json:"request_key"`
	Tier     int            `json:"tier"`
	Prompt   string         `json:"prompt"`
	Tokens   int            `json:"max_tokens"`
	Cap      uint64         `json:"max_cost_sompi"`
	Decision *decisionInput `json:"decision,omitempty"`
	ModelID  string         `json:"model_id,omitempty"`
}

type decisionInput struct {
	Type         string  `json:"type"`
	State        *string `json:"state"`
	Instructions string  `json:"instructions"`
	Options      []struct {
		Key         *string `json:"key"`
		Description string  `json:"description"`
	} `json:"options"`
}

func (d decisionInput) validate() error {
	if d.State == nil || len(d.Options) == 0 || len(d.Options) > 255 {
		return errors.New("provide a decision state and 1 to 255 options")
	}
	if d.Type != "choice" && d.Type != "score" && d.Type != "yes_no" {
		return errors.New("decision type must be choice, score or yes_no")
	}
	// The wallet checks the exact token count of the active model.
	size := 15 + len(*d.State) + len(d.Instructions)
	for _, option := range d.Options {
		if option.Key == nil || (d.Type == "choice" && *option.Key == "") || (d.Type == "score" && option.Description == "") {
			return errors.New("provide an option key and a description for each score option")
		}
		size += 8 + len(*option.Key) + len(option.Description)
	}
	if d.Type == "yes_no" && (len(d.Options) != 2 || *d.Options[0].Key != "false" || *d.Options[1].Key != "true") {
		return errors.New("yes_no options must be ordered false, then true")
	}
	if size > maxPromptBytes {
		return errors.New("the decision must fit the model's context")
	}
	return nil
}

type hostedTask struct {
	ID            string    `json:"id"`
	Fingerprint   string    `json:"fingerprint"`
	TransactionID string    `json:"transaction_id"`
	Cost          uint64    `json:"cost_sompi"`
	Created       time.Time `json:"created_at"`
	ModelID       string    `json:"model_id,omitempty"`
}

type agentCommands interface {
	run(context.Context, string, []string, []byte) ([]byte, error)
}

type hostedService struct {
	server  *server
	root    string
	agent   agentCommands
	locks   [64]sync.Mutex
	origins map[string]bool
	// Serializes the creation and key renewal of deposit accounts.
	deposits sync.Mutex
	// Whether anyone may open a deposit account online (KERYX_DEPOSIT_SIGNUP=1).
	signup bool
}

type nativeAgent struct {
	binary  string
	network string
}

// Arguments are fixed commands and generated IDs. Prompts travel through stdin.
func (agent nativeAgent) run(ctx context.Context, wallet string, args []string, input []byte) ([]byte, error) {
	ctx, cancel := context.WithTimeout(ctx, 45*time.Second)
	defer cancel()
	command := exec.CommandContext(ctx, agent.binary, args...)
	command.Env = append(os.Environ(), "KERYX_AGENT_DATA_DIR="+wallet, "KERYX_NETWORK="+agent.network)
	command.Stdin = bytes.NewReader(input)
	var output bytes.Buffer
	command.Stdout = &output
	var failure bytes.Buffer
	command.Stderr = &failure
	if err := command.Run(); err != nil {
		if reason := publicReason(failure.String()); reason != "" {
			return nil, errors.New(reason)
		}
		log.Printf("Wallet operation %s failed: %v: %.300s", args[0], err, failure.String())
		return nil, fmt.Errorf("wallet operation %s failed; check node readiness, wallet funding and reserved inputs", args[0])
	}
	if output.Len() > 3<<20 {
		return nil, errors.New("wallet response too large")
	}
	return output.Bytes(), nil
}

// publicReason returns the wallet's own explanation when the caller can act on it.
func publicReason(failure string) string {
	line, _, _ := strings.Cut(strings.TrimPrefix(failure, "Error: "), "\n")
	for _, known := range []string{
		"the request would cost", "wallet needs", "the wallet's change is not spendable", "no eligible miner",
		"the prompt ", "max_tokens must", "the decision ", "Not sent:",
	} {
		if strings.HasPrefix(line, known) {
			return line
		}
	}
	return ""
}

func validAccount(id string) bool {
	if len(id) == 0 || len(id) > 48 {
		return false
	}
	for _, c := range id {
		if (c < 'a' || c > 'z') && (c < '0' || c > '9') && c != '-' {
			return false
		}
	}
	return true
}

func newHosted(s *server, root, binary string) (*hostedService, error) {
	abs, err := filepath.Abs(root)
	if err != nil {
		return nil, err
	}
	if err := os.MkdirAll(filepath.Join(abs, "accounts"), 0700); err != nil {
		return nil, err
	}
	if err := s.registry.db.Update(func(tx *bolt.Tx) error {
		_, err := tx.CreateBucketIfNotExists(hostedBucket)
		return err
	}); err != nil {
		return nil, err
	}
	origins := map[string]bool{}
	for _, origin := range strings.Split(env("KERYX_MCP_ORIGINS", ""), ",") {
		if origin = strings.TrimSpace(origin); origin != "" {
			origins[origin] = true
		}
	}
	return &hostedService{server: s, root: abs, agent: nativeAgent{binary: binary, network: s.network}, origins: origins, signup: env("KERYX_DEPOSIT_SIGNUP", "0") == "1"}, nil
}

func agentBinary() (string, error) {
	if path := os.Getenv("KERYX_AGENT_BINARY"); path != "" {
		return filepath.Abs(path)
	}
	executable, err := os.Executable()
	if err != nil {
		return "", err
	}
	name := "keryx-agent"
	if strings.HasSuffix(strings.ToLower(executable), ".exe") {
		name += ".exe"
	}
	return filepath.Join(filepath.Dir(executable), name), nil
}

// createDeposit opens an account paid from the user's own deposit: NAME USER_PUBKEY then the daily limit.
func createDeposit(args []string) error {
	if len(args) != 3 || !hashText(args[1]) {
		return errors.New("usage: keryx-agent-api deposit-create NAME USER_PUBKEY MAX_DAILY_SOMPI")
	}
	return createAccountFor([]string{args[0], "0", args[2]}, args[1])
}

func createAccount(args []string) error {
	return createAccountFor(args, "")
}

func createAccountFor(args []string, userPubkey string) error {
	if len(args) != 3 || !validAccount(args[0]) {
		return errors.New("usage: keryx-agent-api account-create NAME MAX_REQUEST_SOMPI MAX_DAILY_SOMPI")
	}
	perRequest, err := strconv.ParseUint(args[1], 10, 64)
	if err != nil {
		return err
	}
	perDay, err := strconv.ParseUint(args[2], 10, 64)
	if err != nil || perDay == 0 || perRequest > perDay || (perRequest == 0 && userPubkey == "") {
		return errors.New("the limits must be positive and max_daily must cover max_request")
	}
	network := env("KERYX_NETWORK", "mainnet")
	if network != "mainnet" && network != "testnet-10" {
		return errors.New("unsupported KERYX_NETWORK")
	}
	root, err := filepath.Abs(env("KERYX_API_DATA_DIR", "keryx-relay-"+network))
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Join(root, "accounts"), 0700); err != nil {
		return err
	}
	path := filepath.Join(root, "accounts", args[0]+".json")
	if _, err := os.Stat(path); err == nil {
		return errors.New("account already exists")
	} else if !errors.Is(err, os.ErrNotExist) {
		return err
	}
	binary, err := agentBinary()
	if err != nil {
		return err
	}
	agent := nativeAgent{binary: binary, network: network}
	command := []string{"init"}
	if userPubkey != "" {
		command = []string{"deposit-init", userPubkey}
	}
	output, err := agent.run(context.Background(), filepath.Join(root, "wallets", args[0]), command, nil)
	if err != nil {
		return err
	}
	var initialized struct {
		Address string `json:"funding_address"`
		Service string `json:"service_pubkey"`
		Version int    `json:"script_version"`
	}
	if err := json.Unmarshal(output, &initialized); err != nil || initialized.Address == "" {
		return errors.New("wallet did not return its funding address")
	}
	secret := make([]byte, 32)
	if _, err := rand.Read(secret); err != nil {
		return err
	}
	token := "kx_" + args[0] + "_" + hex.EncodeToString(secret)
	hash := sha256.Sum256([]byte(token))
	account := account{ID: args[0], Network: network, TokenHash: hex.EncodeToString(hash[:]), FundingAddress: initialized.Address, MaxRequest: perRequest, MaxDaily: perDay, UserPubkey: userPubkey, ServicePubkey: initialized.Service, ScriptVersion: initialized.Version}
	data, err := json.MarshalIndent(account, "", "  ")
	if err != nil {
		return err
	}
	file, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
	if err != nil {
		return err
	}
	_, writeErr := file.Write(data)
	syncErr := file.Sync()
	closeErr := file.Close()
	if err := errors.Join(writeErr, syncErr, closeErr); err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(map[string]any{"account": account.ID, "api_key": token, "funding_address": account.FundingAddress, "network": network, "wallet_custody": custody(&account)})
}

func (h *hostedService) authenticate(r *http.Request) (*account, error) {
	parts := strings.Fields(r.Header.Get("Authorization"))
	if len(parts) != 2 || !strings.EqualFold(parts[0], "Bearer") {
		return nil, errors.New("unauthorized")
	}
	token := parts[1]
	if !strings.HasPrefix(token, "kx_") {
		return nil, errors.New("unauthorized")
	}
	last := strings.LastIndexByte(token, '_')
	if last < 3 || !validAccount(token[3:last]) || len(token[last+1:]) != 64 {
		return nil, errors.New("unauthorized")
	}
	bytes, err := os.ReadFile(filepath.Join(h.root, "accounts", token[3:last]+".json"))
	if err != nil {
		return nil, errors.New("unauthorized")
	}
	var account account
	if json.Unmarshal(bytes, &account) != nil || account.Disabled || account.Network != h.server.network || account.ID != token[3:last] {
		return nil, errors.New("unauthorized")
	}
	saved, err := hex.DecodeString(account.TokenHash)
	actual := sha256.Sum256([]byte(token))
	if err != nil || subtle.ConstantTimeCompare(saved, actual[:]) != 1 {
		return nil, errors.New("unauthorized")
	}
	return &account, nil
}

func (h *hostedService) wallet(a *account) string { return filepath.Join(h.root, "wallets", a.ID) }

func taskKey(a *account, id string) []byte { return []byte(a.ID + ":" + id) }

func (h *hostedService) reserve(a *account, entry *hostedTask) error {
	return h.server.registry.db.Update(func(tx *bolt.Tx) error {
		bucket := tx.Bucket(hostedBucket)
		key := taskKey(a, entry.ID)
		if bucket.Get(key) != nil {
			return errors.New("request_key already reserved; retry with the same arguments")
		}
		// Records past their retention make room: the registry only has to remember the
		// requests whose answer can still be read.
		expired := time.Now().Add(-hostedRetention)
		var stale [][]byte
		kept := 0
		if err := bucket.ForEach(func(k, v []byte) error {
			var task hostedTask
			if json.Unmarshal(v, &task) == nil && task.Created.Before(expired) {
				stale = append(stale, append([]byte(nil), k...))
			} else {
				kept++
			}
			return nil
		}); err != nil {
			return err
		}
		for _, k := range stale {
			if err := bucket.Delete(k); err != nil {
				return err
			}
		}
		if kept >= hostedCapacity {
			return errors.New("hosted request registry is full")
		}
		used, err := dailyUsage(bucket, a, entry.Created)
		if err != nil {
			return err
		}
		if entry.Cost > a.MaxDaily || used > a.MaxDaily-entry.Cost {
			return errors.New("the daily spending limit is reached")
		}
		encoded, err := json.Marshal(entry)
		if err != nil {
			return err
		}
		return bucket.Put(key, encoded)
	})
}

// budget is the most a new request may cost: the caller's cap, the operator's limit and what the
// daily limit leaves.
func (h *hostedService) budget(a *account, cap uint64, now time.Time) (uint64, error) {
	var used uint64
	err := h.server.registry.db.View(func(tx *bolt.Tx) error {
		var err error
		used, err = dailyUsage(tx.Bucket(hostedBucket), a, now)
		return err
	})
	if err != nil {
		return 0, err
	}
	if used >= a.MaxDaily {
		return 0, errors.New("the daily spending limit is reached")
	}
	budget := min(cap, a.MaxDaily-used)
	if a.MaxRequest != 0 {
		budget = min(budget, a.MaxRequest)
	}
	if budget == 0 {
		return 0, errors.New("max_cost_sompi must be positive")
	}
	return budget, nil
}

func dailyUsage(bucket *bolt.Bucket, a *account, now time.Time) (uint64, error) {
	var total uint64
	prefix := []byte(a.ID + ":")
	cursor := bucket.Cursor()
	for key, value := cursor.Seek(prefix); key != nil && bytes.HasPrefix(key, prefix); key, value = cursor.Next() {
		var task hostedTask
		if err := json.Unmarshal(value, &task); err != nil {
			return 0, err
		}
		if task.Created.UTC().Format("2006-01-02") == now.UTC().Format("2006-01-02") {
			if ^uint64(0)-total < task.Cost {
				return 0, errors.New("daily usage overflow")
			}
			total += task.Cost
		}
	}
	return total, nil
}

func (h *hostedService) getTask(a *account, id string) (*hostedTask, error) {
	if !hashText(id) {
		return nil, errUnknownRequest
	}
	var task hostedTask
	err := h.server.registry.db.View(func(tx *bolt.Tx) error {
		value := tx.Bucket(hostedBucket).Get(taskKey(a, id))
		if value == nil {
			return errUnknownRequest
		}
		return json.Unmarshal(value, &task)
	})
	if err != nil {
		return nil, err
	}
	return &task, nil
}

func (h *hostedService) saveTask(a *account, task *hostedTask) error {
	return h.server.registry.db.Update(func(tx *bolt.Tx) error {
		raw, err := json.Marshal(task)
		if err != nil {
			return err
		}
		return tx.Bucket(hostedBucket).Put(taskKey(a, task.ID), raw)
	})
}

func (h *hostedService) dropTask(a *account, id string) error {
	return h.server.registry.db.Update(func(tx *bolt.Tx) error {
		return tx.Bucket(hostedBucket).Delete(taskKey(a, id))
	})
}

func (h *hostedService) ask(ctx context.Context, a *account, input askInput) (any, error) {
	if input.Tier < 0 || input.Tier >= len(h19Models) || len(input.Key) < 1 || len(input.Key) > 128 {
		return nil, errors.New("provide a request_key and tier 0 to 8")
	}
	if input.ModelID != "" && !hashText(input.ModelID) {
		return nil, errors.New("model_id must be the lowercase hash from the model catalog")
	}
	if input.Decision == nil {
		if input.Tokens == 0 {
			input.Tokens = 256
		}
		if strings.TrimSpace(input.Prompt) == "" || len(input.Prompt) > maxPromptBytes || input.Tokens < 1 || input.Tokens > 4096 {
			return nil, errors.New("chat requires a prompt and max_tokens 1 to 4096")
		}
	} else {
		if input.Prompt != "" || input.Tokens != 0 {
			return nil, errors.New("decisions do not take a chat prompt or a positive token budget")
		}
		if err := input.Decision.validate(); err != nil {
			return nil, err
		}
	}
	// Serialize wallet access and task transitions for this account.
	guard := h.accountLock(a)
	if !guard.TryLock() {
		return nil, errors.New("another request uses this account; retry with the same request_key")
	}
	defer guard.Unlock()
	raw, _ := json.Marshal(input)
	digest := sha256.Sum256(raw)
	fingerprint := hex.EncodeToString(digest[:])
	key := sha256.Sum256([]byte(a.ID + ":" + input.Key))
	id := hex.EncodeToString(key[:])
	task, err := h.getTask(a, id)
	if err != nil && !errors.Is(err, errUnknownRequest) {
		return nil, err
	}
	if task == nil {
		info, err := h.server.info(ctx)
		if err != nil || !info.Synced || info.DAA < h.server.activation {
			return nil, errors.New("the node must be synced past the inference activation")
		}
		list := modelsAt(info.Network, info.DAA)
		if input.Tier >= len(list) {
			return nil, errors.New("tier is outside the active model lineup")
		}
		selected := list[input.Tier]
		if input.ModelID != "" && input.ModelID != selected.ID {
			return nil, errors.New("model_id is not active at this tier; refresh the model catalog")
		}
		if (selected.Kind == decisionModel) != (input.Decision != nil) {
			return nil, fmt.Errorf("this tier requires a %s request", selected.Kind)
		}
		task = &hostedTask{ID: id, Fingerprint: fingerprint, Created: time.Now().UTC(), ModelID: selected.ID}
		// The exact price is known once the wallet has read the prompt: until then the whole budget is held.
		if task.Cost, err = h.budget(a, input.Cap, task.Created); err != nil {
			return nil, err
		}
		if selected.Price == 0 && task.Cost < selected.Reward+minimumFee {
			return nil, errors.New("the request exceeds its spending limit")
		}
		if err := h.reserve(a, task); err != nil {
			return nil, err
		}
	} else if task.Fingerprint != fingerprint {
		return nil, errors.New("request_key already belongs to a different request")
	} else if input.Cap < task.Cost || (a.MaxRequest != 0 && task.Cost > a.MaxRequest) {
		return nil, errors.New("the request exceeds its spending limit")
	}
	if task.TransactionID == "" {
		modelID := task.ModelID
		if modelID == "" {
			// Older reservations always used the pre-H18 model at this tier.
			if input.Tier >= len(legacyModels) {
				return nil, errors.New("saved request has an invalid legacy tier")
			}
			modelID = legacyModels[input.Tier].ID
		}
		prepared := map[string]any{"tier": input.Tier, "prompt": input.Prompt, "max_tokens": input.Tokens, "max_cost_sompi": task.Cost}
		if input.Decision != nil {
			prepared["decision"] = input.Decision
		}
		preparedInput, _ := json.Marshal(prepared)
		raw, err := h.agent.run(ctx, h.wallet(a), []string{"prepare-job", task.ID, modelID}, preparedInput)
		if err != nil {
			// Nothing was submitted: free the daily budget. A retry reserves again under the same ID.
			_ = h.dropTask(a, task.ID)
			return nil, err
		}
		var receipt struct {
			ID   string `json:"transaction_id"`
			Cost uint64 `json:"cost_sompi"`
		}
		if json.Unmarshal(raw, &receipt) != nil || !hashText(receipt.ID) || receipt.Cost == 0 || receipt.Cost > task.Cost {
			return nil, errors.New("wallet returned an unexpected signed request")
		}
		task.Cost = receipt.Cost
		task.TransactionID = receipt.ID
		if err := h.saveTask(a, task); err != nil {
			return nil, err
		}
	}
	public, err := h.agent.run(ctx, h.wallet(a), []string{"export", task.TransactionID}, nil)
	if err != nil {
		return nil, err
	}
	r, _ := http.NewRequestWithContext(ctx, http.MethodPost, "http://relay/v1/requests", bytes.NewReader(public))
	response := &internalResponse{header: make(http.Header)}
	h.server.submit(response, r)
	if response.status == http.StatusConflict {
		return nil, errors.New("the original model is no longer active; check the original request's status")
	}
	if response.status != http.StatusAccepted {
		return nil, errors.New("the node has not accepted the request; retry with the same request_key")
	}
	var state struct{ State string }
	if json.Unmarshal(response.body.Bytes(), &state) != nil {
		return nil, errors.New("invalid relay submission response")
	}
	return map[string]any{"request_id": task.ID, "transaction_id": task.TransactionID, "state": state.State, "cost_sompi": task.Cost, "poll_after_seconds": 3}, nil
}

func (h *hostedService) accountLock(a *account) *sync.Mutex {
	hash := sha256.Sum256([]byte(a.ID))
	return &h.locks[int(hash[0])%len(h.locks)]
}

func (h *hostedService) result(ctx context.Context, a *account, id string) (any, error) {
	guard := h.accountLock(a)
	if !guard.TryLock() {
		return nil, errors.New("account is busy; retry shortly")
	}
	defer guard.Unlock()
	task, err := h.getTask(a, id)
	if err != nil {
		return nil, err
	}
	if task.TransactionID == "" {
		return map[string]any{"request_id": id, "state": "preparing", "retry": "retry keryx_ask with the original request_key and arguments"}, nil
	}
	r, _ := http.NewRequestWithContext(ctx, http.MethodGet, "http://relay/v1/requests/"+task.TransactionID, nil)
	r.SetPathValue("id", task.TransactionID)
	response := &internalResponse{header: make(http.Header)}
	h.server.status(response, r)
	if response.status != http.StatusOK {
		return nil, errors.New("request chain data is temporarily unavailable or outside the relay retention window")
	}
	decoded, err := h.agent.run(ctx, h.wallet(a), []string{"decode", task.TransactionID}, response.body.Bytes())
	if err != nil {
		return nil, err
	}
	var result map[string]any
	if err := json.Unmarshal(decoded, &result); err != nil {
		return nil, err
	}
	result["request_id"] = id
	result["poll_after_seconds"] = 3
	return result, nil
}

// custody says who can withdraw the account's funds.
func custody(a *account) string {
	if a.UserPubkey != "" {
		return "user"
	}
	return "server"
}

func (h *hostedService) accountInfo(a *account) (any, error) {
	var used uint64
	err := h.server.registry.db.View(func(tx *bolt.Tx) error {
		var err error
		used, err = dailyUsage(tx.Bucket(hostedBucket), a, time.Now())
		return err
	})
	info := map[string]any{"account": a.ID, "network": a.Network, "funding_address": a.FundingAddress, "max_daily_sompi": a.MaxDaily, "reserved_today_sompi": used, "wallet_custody": custody(a), "day_timezone": "UTC", "unit": "sompi (1 KRX = 100000000 sompi)"}
	if a.MaxRequest != 0 {
		info["max_request_sompi"] = a.MaxRequest
	}
	var balance struct {
		Balance uint64 `json:"balance"`
	}
	if h.server.rpc != nil && h.server.rpc.call(context.Background(), "getBalanceByAddress", map[string]any{"address": a.FundingAddress}, &balance) == nil {
		info["balance_sompi"] = balance.Balance
	}
	if a.UserPubkey != "" {
		info["user_pubkey"] = a.UserPubkey
		info["service_pubkey"] = a.ServicePubkey
		if a.ScriptVersion != 0 {
			info["script_version"] = a.ScriptVersion
		}
	}
	return info, err
}

type internalResponse struct {
	header http.Header
	body   bytes.Buffer
	status int
}

func (r *internalResponse) Header() http.Header { return r.header }
func (r *internalResponse) WriteHeader(status int) {
	if r.status == 0 {
		r.status = status
	}
}
func (r *internalResponse) Write(data []byte) (int, error) {
	if r.status == 0 {
		r.status = 200
	}
	return r.body.Write(data)
}

// maxHostedBody leaves room for the JSON escapes of the largest prompt.
const maxHostedBody = 2 << 20

func readObject(r *http.Request, value any) error {
	decoder := json.NewDecoder(io.LimitReader(r.Body, maxHostedBody))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(value); err != nil {
		return err
	}
	if decoder.Decode(new(any)) != io.EOF {
		return errors.New("expected one JSON object")
	}
	return nil
}
