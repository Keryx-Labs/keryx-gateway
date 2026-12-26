package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const firstContact = 189_350_000

// splitRequest builds a request to `m` whose sealed prompt travels in parts.
func splitRequest(t *testing.T, m model, sealed []byte) (transaction, []string) {
	t.Helper()
	le := binary.LittleEndian
	reward, fee := m.quote(minPricedTokens+6*listedAnswer, 3_800_000)
	payload, _ := hex.DecodeString(m.ID)
	payload = le.AppendUint32(payload, listedAnswer)
	payload = le.AppendUint64(payload, reward)
	payload = le.AppendUint64(payload, fee)
	payload = append(payload, 0, 'K', 'X', 'P', 3, 2)
	payload = append(payload, make([]byte, 32+12)...)
	payload = append(payload, 1)
	payload = append(payload, make([]byte, 80)...)
	payload = le.AppendUint32(payload, minPricedTokens)
	payload = le.AppendUint32(payload, uint32(len(sealed)))
	var parts []string
	for start := 0; start < len(sealed); start += promptPartLen {
		part := sealed[start:min(start+promptPartLen, len(sealed))]
		hash := sha256.Sum256(part)
		payload = append(payload, hash[:]...)
		parts = append(parts, hex.EncodeToString(part))
	}
	return transaction{
		Inputs:       []txInput{{Outpoint: outpoint{TransactionID: strings.Repeat("e", 64)}, SignatureScript: "51", SigOpCount: 1}},
		Outputs:      []txOutput{{Value: 1_000_000_000, ScriptPublicKey: "000020" + strings.Repeat("a", 64) + "ac"}, {Value: reward, ScriptPublicKey: vaultScript}},
		SubnetworkID: aiRequestSubnet, Payload: hex.EncodeToString(payload),
	}, parts
}

// partNode takes requests and refuses the parts listed in `refuse`, once each time they come.
type partNode struct {
	requests int
	parts    []string
	refuse   int
}

func (n *partNode) call(_ context.Context, method string, params any, result any) error {
	answer := func(value any) error {
		raw, _ := json.Marshal(value)
		return json.Unmarshal(raw, result)
	}
	switch method {
	case "getServerInfo":
		return answer(nodeInfo{Network: "mainnet", Synced: true, DAA: firstContact})
	case "getSink":
		return answer(map[string]string{"sink": strings.Repeat("a", 64)})
	case "getKrxRate":
		return answer(map[string]any{"active": true, "rate": 7_600_000})
	case "getServiceProviders":
		return answer(map[string]any{"virtualDaaScore": firstContact})
	case "submitTransaction":
		tx := params.(map[string]any)["transaction"].(transaction)
		payload, _ := hex.DecodeString(tx.Payload)
		if tx.SubnetworkID == aiPartSubnet {
			if n.refuse > 0 {
				n.refuse--
				return &rpcRejection{Message: "simulated refusal"}
			}
			n.parts = append(n.parts, tx.Payload)
		} else {
			n.requests++
		}
		id, err := tx.id(payload)
		if err != nil {
			return err
		}
		return answer(map[string]string{"transactionId": id})
	}
	return errors.New("unexpected RPC call: " + method)
}

func TestLongPromptIsSentInParts(t *testing.T) {
	partRetryDelay = time.Millisecond
	registry, err := openRegistry(filepath.Join(t.TempDir(), "relay.db"), "mainnet", 32)
	if err != nil {
		t.Fatal(err)
	}
	defer registry.db.Close()
	node := &partNode{refuse: 1 + partAttempts}
	s := &server{rpc: node, network: "mainnet", activation: 1, registry: registry, inFlight: make(chan struct{}, 4)}
	api := s.routes()
	sealed := make([]byte, 2*promptPartLen+100)
	for i := range sealed {
		sealed[i] = byte(i / promptPartLen)
	}
	tx, parts := splitRequest(t, h19Models[8], sealed)
	post := func(parts []string) *httptest.ResponseRecorder {
		body, _ := json.Marshal(map[string]any{"network": "mainnet", "transaction": tx, "parts": parts})
		reply := httptest.NewRecorder()
		api.ServeHTTP(reply, httptest.NewRequest("POST", "/v1/requests", bytes.NewReader(body)))
		return reply
	}
	for _, wrong := range [][]string{nil, parts[:2], {parts[1], parts[1], parts[2]}} {
		if reply := post(wrong); reply.Code != http.StatusBadRequest {
			t.Fatalf("wrong parts accepted: %d %s", reply.Code, reply.Body)
		}
	}
	if node.requests != 0 {
		t.Fatal("a request without its parts was sent")
	}
	if reply := post(parts); reply.Code != http.StatusServiceUnavailable || !strings.Contains(reply.Body.String(), "parts_incomplete") {
		t.Fatalf("missing part not reported: %d %s", reply.Code, reply.Body)
	}
	// The same request again sends the missing parts, not a second request.
	if reply := post(parts); reply.Code != http.StatusAccepted || node.requests != 1 || len(node.parts) != 3 {
		t.Fatalf("resumed: %d %s, %d requests, %d parts", reply.Code, reply.Body, node.requests, len(node.parts))
	}
	if reply := post(parts); reply.Code != http.StatusAccepted || len(node.parts) != 3 {
		t.Fatal("parts were sent twice")
	}
	payload, _ := hex.DecodeString(tx.Payload)
	id, _ := tx.id(payload)
	for index, part := range node.parts {
		if want := id + hex.EncodeToString([]byte{byte(index)}) + parts[index]; part != want {
			t.Fatalf("part %d is malformed", index)
		}
	}
}

func TestFirstContactCatalogFollowsTheRate(t *testing.T) {
	s := &server{rpc: &partNode{}, network: "mainnet", activation: 1, inFlight: make(chan struct{}, 4)}
	reply := httptest.NewRecorder()
	s.routes().ServeHTTP(reply, httptest.NewRequest("GET", "/v1/models", nil))
	var catalog struct{ Models []model }
	if reply.Code != 200 || json.Unmarshal(reply.Body.Bytes(), &catalog) != nil || len(catalog.Models) != 9 {
		t.Fatalf("catalog: %d %s", reply.Code, reply.Body)
	}
	// 2 500e-8 USD x 2.536 thousand tokens at 0.00076 USD per KRX.
	if top := catalog.Models[8]; top.Cost != 8_342_106 || top.Fee != 834_211 || top.PriceUSD != 0.025 {
		t.Fatalf("tier 8: %+v", top)
	}
	if first := catalog.Models[0]; first.Kind != decisionModel || first.Cost != 657_895 {
		t.Fatalf("tier 0: %+v", first)
	}
}

// pricedWallet signs a request whose exact price is `cost`.
type pricedWallet struct {
	tx     transaction
	parts  []string
	cost   uint64
	budget uint64
}

func (w *pricedWallet) run(_ context.Context, _ string, args []string, raw []byte) ([]byte, error) {
	switch args[0] {
	case "prepare-job":
		var input struct {
			Budget uint64 `json:"max_cost_sompi"`
		}
		json.Unmarshal(raw, &input)
		w.budget = input.Budget
		if w.cost > input.Budget {
			return nil, errors.New(publicReason("Error: the request would cost 5 sompi, above the specified budget\n"))
		}
		payload, _ := hex.DecodeString(w.tx.Payload)
		id, _ := w.tx.id(payload)
		return json.Marshal(map[string]any{"transaction_id": id, "cost_sompi": w.cost})
	case "export":
		return json.Marshal(map[string]any{"network": "mainnet", "transaction": w.tx, "parts": w.parts})
	}
	return nil, errors.New("unexpected wallet operation")
}

func TestHostedRequestIsChargedItsExactPrice(t *testing.T) {
	root := t.TempDir()
	registry, err := openRegistry(filepath.Join(root, "relay.db"), "mainnet", 32)
	if err != nil {
		t.Fatal(err)
	}
	defer registry.db.Close()
	s := &server{rpc: &partNode{}, network: "mainnet", activation: 1, registry: registry, inFlight: make(chan struct{}, 4)}
	h, err := newHosted(s, root, "unused-test-binary")
	if err != nil {
		t.Fatal(err)
	}
	wallet := &pricedWallet{cost: 5}
	wallet.tx, wallet.parts = splitRequest(t, h19Models[8], bytes.Repeat([]byte{7}, promptPartLen+1))
	h.agent = wallet
	a := &account{ID: "alice", Network: "mainnet", UserPubkey: strings.Repeat("a", 64), MaxDaily: 12}
	ask := func(key string, cap uint64) (any, error) {
		return h.ask(context.Background(), a, askInput{Key: key, Tier: 8, Prompt: "question", Tokens: 256, Cap: cap})
	}
	used := func() uint64 {
		info, err := h.accountInfo(a)
		if err != nil {
			t.Fatal(err)
		}
		return info.(map[string]any)["reserved_today_sompi"].(uint64)
	}
	if _, err := ask("low", 4); err == nil || !strings.Contains(err.Error(), "would cost") || used() != 0 {
		t.Fatalf("a request above its cap: %v, %d used", err, used())
	}
	first, err := ask("one", 1_000)
	if err != nil || first.(map[string]any)["cost_sompi"] != uint64(5) || wallet.budget != 12 || used() != 5 {
		t.Fatalf("exact price: %v %v, budget %d, used %d", first, err, wallet.budget, used())
	}
	if _, err := ask("one", 1_000); err != nil || used() != 5 {
		t.Fatalf("a retry was charged again: %v", err)
	}
	if _, err := ask("two", 1_000); err != nil || wallet.budget != 7 || used() != 10 {
		t.Fatalf("second request: %v, budget %d, used %d", err, wallet.budget, used())
	}
	if _, err := ask("three", 1_000); err == nil || used() != 10 {
		t.Fatal("the daily limit was exceeded")
	}
}
