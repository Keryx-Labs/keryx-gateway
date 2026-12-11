package main

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"time"
)

// An account paid from a deposit the user keeps control of. The user's wallet signs the terms,
// so nobody else can open an account, or get a new API key, for that key.

const (
	maxDepositAccounts = 5000
	depositAuthWindow  = 10 * time.Minute
	maxDepositCap      = 100 * 100_000_000
	maxDepositDaily    = 10_000 * 100_000_000
)

type depositRequest struct {
	UserPubkey string `json:"user_pubkey"`
	MaxRequest uint64 `json:"max_request_sompi"`
	MaxDaily   uint64 `json:"max_daily_sompi"`
	Timestamp  int64  `json:"timestamp"`
	Signature  string `json:"signature"`
}

// cors lets the pages listed in KERYX_MCP_ORIGINS call the deposit route from a browser.
func (h *hostedService) cors(w http.ResponseWriter, r *http.Request) bool {
	origin := r.Header.Get("Origin")
	if origin == "" {
		return true
	}
	if !h.origins[origin] {
		problem(w, http.StatusForbidden, "origin_not_allowed", "This origin may not call the service.")
		return false
	}
	w.Header().Set("Access-Control-Allow-Origin", origin)
	w.Header().Set("Access-Control-Allow-Headers", "Content-Type")
	w.Header().Set("Access-Control-Allow-Methods", "POST, OPTIONS")
	w.Header().Set("Vary", "Origin")
	return true
}

func (h *hostedService) depositPreflight(w http.ResponseWriter, r *http.Request) {
	if h.cors(w, r) {
		w.WriteHeader(http.StatusNoContent)
	}
}

// openDeposit creates the account of a user's deposit, or issues a new API key for it.
func (h *hostedService) openDeposit(w http.ResponseWriter, r *http.Request) {
	if !h.cors(w, r) {
		return
	}
	var input depositRequest
	decoder := json.NewDecoder(io.LimitReader(r.Body, 4096))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&input) != nil || !hashText(input.UserPubkey) || len(input.Signature) != 128 {
		problem(w, http.StatusBadRequest, "invalid_request", "Send user_pubkey, max_request_sompi, max_daily_sompi, timestamp and signature.")
		return
	}
	if input.MaxRequest < 80_000_000 || input.MaxRequest > maxDepositCap || input.MaxDaily < input.MaxRequest || input.MaxDaily > maxDepositDaily {
		problem(w, http.StatusBadRequest, "invalid_limits", "The limits must cover one request, and the daily limit must cover the request limit.")
		return
	}
	age := time.Since(time.Unix(input.Timestamp, 0))
	if age > depositAuthWindow || age < -depositAuthWindow {
		problem(w, http.StatusUnauthorized, "stale_signature", "Sign the request again: its timestamp is too far from the current time.")
		return
	}
	check := []string{"deposit-auth", input.UserPubkey, strconv.FormatUint(input.MaxRequest, 10), strconv.FormatUint(input.MaxDaily, 10), strconv.FormatInt(input.Timestamp, 10), input.Signature}
	if _, err := h.agent.run(r.Context(), h.root, check, nil); err != nil {
		problem(w, http.StatusUnauthorized, "invalid_signature", "The signature does not match the user key and these terms.")
		return
	}
	created, token, err := h.issueDeposit(r.Context(), input)
	switch {
	case errors.Is(err, errDepositReplay):
		problem(w, http.StatusConflict, "signature_already_used", "Sign the request again with the current time.")
	case errors.Is(err, errDepositMoved):
		problem(w, http.StatusConflict, "deposit_mismatch", "This deposit no longer matches its terms. Contact the service operator before sending funds.")
	case errors.Is(err, errDepositFull):
		problem(w, http.StatusServiceUnavailable, "accounts_full", "The service accepts no new account for now.")
	case err != nil:
		problem(w, http.StatusServiceUnavailable, "account_unavailable", "The account could not be prepared. Retry shortly.")
	default:
		reply(w, http.StatusOK, map[string]any{
			"account": created.ID, "api_key": token, "network": created.Network,
			"funding_address": created.FundingAddress, "service_pubkey": created.ServicePubkey, "float_pubkey": created.FloatPubkey, "script_version": created.ScriptVersion,
			"cap_sompi": created.MaxRequest, "max_daily_sompi": created.MaxDaily, "wallet_custody": custody(created),
		})
	}
}

var (
	errDepositReplay = errors.New("signature already used")
	errDepositFull   = errors.New("too many accounts")
	// The saved deposit address no longer matches what its terms rebuild: never hand it out.
	errDepositMoved = errors.New("deposit address no longer matches its terms")
)

// depositAccountID is stable for a user key and a cap: the same terms always reach the same deposit.
func depositAccountID(userPubkey string, cap uint64) string {
	digest := sha256.Sum256([]byte(userPubkey + ":" + strconv.FormatUint(cap, 10)))
	return "d-" + hex.EncodeToString(digest[:16])
}

func (h *hostedService) issueDeposit(ctx context.Context, input depositRequest) (*account, string, error) {
	h.deposits.Lock()
	defer h.deposits.Unlock()
	id := depositAccountID(input.UserPubkey, input.MaxRequest)
	dir := filepath.Join(h.root, "accounts")
	path := filepath.Join(dir, id+".json")
	var saved account
	switch raw, err := os.ReadFile(path); {
	case err == nil:
		if json.Unmarshal(raw, &saved) != nil || saved.UserPubkey != input.UserPubkey || saved.MaxRequest != input.MaxRequest {
			return nil, "", errors.New("saved deposit account does not match")
		}
		output, err := h.agent.run(ctx, filepath.Join(h.root, "wallets", id), []string{"deposit-info"}, nil)
		if err != nil {
			return nil, "", errDepositMoved
		}
		var current struct {
			Address string `json:"funding_address"`
			Version int    `json:"script_version"`
		}
		if json.Unmarshal(output, &current) != nil || current.Address != saved.FundingAddress {
			return nil, "", errDepositMoved
		}
		// Accounts opened before versions learn theirs from the wallet.
		if saved.ScriptVersion == 0 {
			saved.ScriptVersion = current.Version
		}
		if input.Timestamp <= saved.AuthTime {
			return nil, "", errDepositReplay
		}
	case errors.Is(err, os.ErrNotExist):
		entries, err := os.ReadDir(dir)
		if err != nil {
			return nil, "", err
		}
		if len(entries) >= maxDepositAccounts {
			return nil, "", errDepositFull
		}
		output, err := h.agent.run(ctx, filepath.Join(h.root, "wallets", id), []string{"deposit-init", input.UserPubkey, strconv.FormatUint(input.MaxRequest, 10)}, nil)
		if err != nil {
			return nil, "", err
		}
		var initialized struct {
			Address string `json:"funding_address"`
			Service string `json:"service_pubkey"`
			Float   string `json:"float_pubkey"`
			Version int    `json:"script_version"`
		}
		if json.Unmarshal(output, &initialized) != nil || initialized.Address == "" || !hashText(initialized.Service) || (initialized.Float != "" && !hashText(initialized.Float)) || initialized.Version < 1 {
			return nil, "", errors.New("wallet did not return the deposit")
		}
		saved = account{ID: id, Network: h.server.network, FundingAddress: initialized.Address, MaxRequest: input.MaxRequest, UserPubkey: input.UserPubkey, ServicePubkey: initialized.Service, FloatPubkey: initialized.Float, ScriptVersion: initialized.Version}
	default:
		return nil, "", err
	}
	secret := make([]byte, 32)
	if _, err := rand.Read(secret); err != nil {
		return nil, "", err
	}
	token := "kx_" + id + "_" + hex.EncodeToString(secret)
	hash := sha256.Sum256([]byte(token))
	saved.TokenHash = hex.EncodeToString(hash[:])
	saved.MaxDaily = input.MaxDaily
	saved.AuthTime = input.Timestamp
	data, err := json.MarshalIndent(saved, "", "  ")
	if err != nil {
		return nil, "", err
	}
	// Replace the file in one step: a reader never sees a half-written account.
	temp, err := os.CreateTemp(dir, ".deposit-*")
	if err != nil {
		return nil, "", err
	}
	defer os.Remove(temp.Name())
	if err := errors.Join(temp.Chmod(0600), writeAll(temp, data), temp.Sync(), temp.Close()); err != nil {
		return nil, "", err
	}
	if err := os.Rename(temp.Name(), path); err != nil {
		return nil, "", err
	}
	return &saved, token, nil
}

func writeAll(file *os.File, data []byte) error {
	_, err := file.Write(data)
	return err
}
