package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// depositWallet stands in for the wallet component: one signature is valid, one deposit per directory.
type depositWallet struct {
	created int
	// Set to make the deposit rebuild to another address than the saved one.
	moved bool
}

var goodSignature = strings.Repeat("ab", 64)

func (wallet *depositWallet) run(_ context.Context, _ string, args []string, _ []byte) ([]byte, error) {
	switch args[0] {
	case "deposit-auth":
		if len(args) != 6 || args[5] != goodSignature {
			return nil, errors.New("bad signature")
		}
		return []byte(`{"ok":true}`), nil
	case "deposit-init":
		wallet.created++
		return json.Marshal(map[string]any{"funding_address": "keryx:ptest" + args[2], "service_pubkey": strings.Repeat("cd", 32), "float_pubkey": strings.Repeat("ef", 32), "script_version": 2})
	case "deposit-info":
		if wallet.moved {
			return json.Marshal(map[string]any{"funding_address": "keryx:pmoved", "script_version": 2})
		}
		return json.Marshal(map[string]any{"funding_address": "keryx:ptest500000000", "script_version": 2})
	}
	return nil, errors.New("unexpected wallet operation")
}

func TestDepositAccountCreationAndKeyRenewal(t *testing.T) {
	root := t.TempDir()
	registry, err := openRegistry(filepath.Join(root, "relay.db"), "mainnet", 64)
	if err != nil {
		t.Fatal(err)
	}
	defer registry.db.Close()
	s := &server{network: "mainnet", activation: 140_115_000, registry: registry, inFlight: make(chan struct{}, 16)}
	h, err := newHosted(s, root, "unused-test-binary")
	if err != nil {
		t.Fatal(err)
	}
	wallet := &depositWallet{}
	h.agent = wallet
	h.origins = map[string]bool{"https://app.example": true}
	// Off by default: the route does not exist until the operator opens it.
	s.hosted = h
	closed := httptest.NewRequest("POST", "/v1/deposits", strings.NewReader("{}"))
	closedReply := httptest.NewRecorder()
	s.routes().ServeHTTP(closedReply, closed)
	if closedReply.Code != 404 && closedReply.Code != 405 {
		t.Fatalf("deposit route open by default: %d", closedReply.Code)
	}
	h.signup = true
	s.hosted = h
	api := s.routes()
	user := strings.Repeat("12", 32)
	now := time.Now().Unix()
	post := func(body map[string]any, origin string) (int, map[string]any) {
		raw, _ := json.Marshal(body)
		request := httptest.NewRequest("POST", "/v1/deposits", bytes.NewReader(raw))
		request.Header.Set("Content-Type", "application/json")
		if origin != "" {
			request.Header.Set("Origin", origin)
		}
		res := httptest.NewRecorder()
		api.ServeHTTP(res, request)
		var decoded map[string]any
		json.Unmarshal(res.Body.Bytes(), &decoded)
		return res.Code, decoded
	}
	terms := func(timestamp int64, signature string) map[string]any {
		return map[string]any{"user_pubkey": user, "max_request_sompi": 500_000_000, "max_daily_sompi": 5_000_000_000, "timestamp": timestamp, "signature": signature}
	}
	account := func(key string) int {
		request := httptest.NewRequest("GET", "/v1/account", nil)
		request.Header.Set("Authorization", "Bearer "+key)
		res := httptest.NewRecorder()
		api.ServeHTTP(res, request)
		return res.Code
	}

	if code, _ := post(terms(now, strings.Repeat("00", 64)), ""); code != 401 {
		t.Fatalf("forged signature accepted: %d", code)
	}
	if code, _ := post(terms(now-3600, goodSignature), ""); code != 401 {
		t.Fatalf("stale signature accepted: %d", code)
	}
	if code, _ := post(terms(now, goodSignature), "https://evil.example"); code != 403 {
		t.Fatalf("foreign origin accepted: %d", code)
	}
	low := terms(now, goodSignature)
	low["max_request_sompi"] = 1
	if code, _ := post(low, ""); code != 400 {
		t.Fatalf("limit below one request accepted: %d", code)
	}
	if wallet.created != 0 {
		t.Fatal("a refused request created a deposit")
	}

	code, created := post(terms(now, goodSignature), "https://app.example")
	if code != 200 || created["wallet_custody"] != "user" || created["service_pubkey"] != strings.Repeat("cd", 32) {
		t.Fatalf("creation: %d %v", code, created)
	}
	first := created["api_key"].(string)
	if account(first) != 200 {
		t.Fatal("the new key does not open the account")
	}
	// The same signed request cannot be replayed to take the account over.
	if code, _ := post(terms(now, goodSignature), ""); code != 409 {
		t.Fatalf("replay accepted: %d", code)
	}
	// A newer signed request renews the key on the same deposit.
	code, renewed := post(terms(now+1, goodSignature), "")
	if code != 200 || renewed["funding_address"] != created["funding_address"] || renewed["account"] != created["account"] {
		t.Fatalf("renewal: %d %v", code, renewed)
	}
	if account(first) != 401 || account(renewed["api_key"].(string)) != 200 || wallet.created != 1 {
		t.Fatal("renewal must replace the key without creating another deposit")
	}
	if renewed["script_version"] != float64(2) || renewed["float_pubkey"] != strings.Repeat("ef", 32) {
		t.Fatalf("the reply must carry the script version and float key: %v", renewed)
	}
	// A deposit that no longer rebuilds to its saved address is never handed out again.
	wallet.moved = true
	if code, reply := post(terms(now+2, goodSignature), ""); code != 409 || reply["error"].(map[string]any)["code"] != "deposit_mismatch" {
		t.Fatalf("a moved deposit was handed out: %d %v", code, reply)
	}
}

func TestHostedRegistryForgetsOldRequests(t *testing.T) {
	root := t.TempDir()
	registry, err := openRegistry(filepath.Join(root, "relay.db"), "mainnet", 64)
	if err != nil {
		t.Fatal(err)
	}
	defer registry.db.Close()
	s := &server{network: "mainnet", activation: 140_115_000, registry: registry, inFlight: make(chan struct{}, 16)}
	h, err := newHosted(s, root, "unused-test-binary")
	if err != nil {
		t.Fatal(err)
	}
	a := &account{ID: "alice", MaxRequest: 80_000_000, MaxDaily: 80_000_000}
	old := &hostedTask{ID: strings.Repeat("1", 64), Cost: 80_000_000, Created: time.Now().Add(-hostedRetention - time.Hour)}
	if err := h.saveTask(a, old); err != nil {
		t.Fatal(err)
	}
	fresh := &hostedTask{ID: strings.Repeat("2", 64), Cost: 80_000_000, Created: time.Now().UTC()}
	if err := h.reserve(a, fresh); err != nil {
		t.Fatalf("reserve: %v", err)
	}
	if _, err := h.getTask(a, old.ID); !errors.Is(err, errUnknownRequest) {
		t.Fatalf("an expired request stayed in the registry: %v", err)
	}
	if _, err := h.getTask(a, fresh.ID); err != nil {
		t.Fatalf("the new request is missing: %v", err)
	}
}
