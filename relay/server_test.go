package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

type replay struct {
	txid         string
	chain        json.RawMessage
	targets      int
	tipReads     int
	network      string
	daa          uint64
	providersDAA uint64
}

func (r *replay) call(_ context.Context, method string, params any, result any) error {
	network, daa := r.network, r.daa
	if network == "" {
		network = "mainnet"
	}
	if daa == 0 {
		daa = 153_150_000
	}
	switch method {
	case "getServerInfo":
		raw, _ := json.Marshal(nodeInfo{Network: network, Synced: true, DAA: daa})
		return json.Unmarshal(raw, result)
	case "getServiceProviders":
		if r.providersDAA != 0 {
			daa = r.providersDAA
		}
		id := modelsAt(network, daa)[0].ID
		data := map[string]any{"virtualDaaScore": daa, "providers": []map[string]any{
			{"tier": 0, "modelId": id, "escrowPubkey": strings.Repeat("b", 64)},
			{"tier": 0, "modelId": id, "escrowPubkey": strings.Repeat("b", 64)},
			{"tier": 1, "modelId": id, "escrowPubkey": strings.Repeat("c", 64)},
		}}
		raw, _ := json.Marshal(data)
		return json.Unmarshal(raw, result)
	case "getBalanceByAddress":
		return json.Unmarshal([]byte(`{"balance":1230000000}`), result)
	case "getSink":
		r.tipReads++
		return json.Unmarshal([]byte(`{"sink":"`+strings.Repeat("a", 64)+`"}`), result)
	case "submitTransaction":
		r.targets++
		if params.(map[string]any)["allowOrphan"] != false {
			return errors.New("expected normal mempool submission")
		}
		if r.targets == 1 {
			return errors.New("simulated lost acknowledgment")
		}
		return json.Unmarshal([]byte(`{"transactionId":"`+r.txid+`"}`), result)
	case "getMempoolEntry":
		return errors.New("transaction not visible before retry")
	case "getVirtualChainFromBlock":
		call := params.(map[string]any)
		if call["startHash"] != strings.Repeat("a", 64) || call["minConfirmationCount"] != 10 || call["includeAcceptedTransactionIds"] != true {
			return errors.New("expected persisted pre-broadcast cursor, accepted IDs and minimum confirmations")
		}
		var chain chainBatch
		if err := json.Unmarshal(r.chain, &chain); err != nil {
			return err
		}
		accepted := []map[string]any{}
		for i, block := range chain.Added {
			ids := []string{}
			for _, tx := range chain.Blocks[i].Transactions {
				ids = append(ids, tx.Verbose.ID)
			}
			accepted = append(accepted, map[string]any{"acceptingBlockHash": block, "acceptedTransactionIds": ids})
		}
		raw, _ := json.Marshal(map[string]any{
			"removedChainBlockHashes": chain.Removed, "addedChainBlockHashes": chain.Added, "acceptedTransactionIds": accepted,
		})
		return json.Unmarshal(raw, result)
	case "getBlocks":
		call := params.(map[string]any)
		if call["lowHash"] != strings.Repeat("a", 64) || call["includeTransactions"] != true {
			return errors.New("expected blocks with transactions from the cursor")
		}
		var chain chainBatch
		if err := json.Unmarshal(r.chain, &chain); err != nil {
			return err
		}
		txs := []blockTransaction{}
		for _, block := range chain.Blocks {
			txs = append(txs, block.Transactions...)
		}
		raw, _ := json.Marshal(map[string]any{
			"blockHashes": []string{strings.Repeat("a", 64)},
			"blocks":      []map[string]any{{"transactions": txs}},
		})
		return json.Unmarshal(raw, result)
	default:
		return errors.New("unexpected RPC call: " + method)
	}
}

func TestSubmitRetryAndFetchNativeEncryptedAnswer(t *testing.T) {
	raw, err := os.ReadFile("testdata/native.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Submit    json.RawMessage
		ID        string
		AnswerID  string `json:"answer_id"`
		Escrow    string
		Encrypted string
		Chain     json.RawMessage
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}

	db := filepath.Join(t.TempDir(), "relay.db")
	rpc := &replay{txid: fixture.ID, chain: fixture.Chain}
	start := func() (*registry, http.Handler) {
		saved, err := openRegistry(db, "mainnet", 32)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { saved.db.Close() })
		s := &server{rpc: rpc, network: "mainnet", activation: 140_115_000, registry: saved, inFlight: make(chan struct{}, 4)}
		return saved, s.routes()
	}
	saved, handler := start()
	submit := func(body []byte) *httptest.ResponseRecorder {
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, httptest.NewRequest("POST", "/v1/requests", bytes.NewReader(body)))
		return rec
	}
	first := submit(fixture.Submit)
	if first.Code != http.StatusAccepted || !strings.Contains(first.Body.String(), `"state":"broadcast_unconfirmed"`) {
		t.Fatalf("expected uncertain broadcast, got %d %s", first.Code, first.Body)
	}
	rpc.daa = 171_205_000
	if cutover := submit(fixture.Submit); cutover.Code != http.StatusAccepted || !strings.Contains(cutover.Body.String(), `"state":"broadcast_unconfirmed"`) || rpc.targets != 1 {
		t.Fatalf("uncertain legacy submission changed at H18: %d %s", cutover.Code, cutover.Body)
	}
	rpc.daa = 153_150_000
	if err := saved.db.Close(); err != nil {
		t.Fatal(err)
	}
	_, handler = start()

	for _, input := range []struct {
		body []byte
		want string
	}{
		{fixture.Submit, "submitted"},
		{fixture.Submit, "submitted"},
	} {
		reply := submit(input.body)
		if reply.Code != http.StatusAccepted || !strings.Contains(reply.Body.String(), `"state":"`+input.want+`"`) ||
			reply.Header().Get("Location") != "/v1/requests/"+fixture.ID {
			t.Fatalf("retry returned %d %s", reply.Code, reply.Body)
		}
	}
	if rpc.targets != 2 || rpc.tipReads != 1 {
		t.Fatalf("expected one retry and original cursor, got %d broadcasts and %d tip reads", rpc.targets, rpc.tipReads)
	}
	rpc.daa = 171_205_000
	if reply := submit(fixture.Submit); reply.Code != http.StatusAccepted || rpc.targets != 2 {
		t.Fatalf("recorded legacy submission changed at H18: %d %s", reply.Code, reply.Body)
	}

	got := httptest.NewRecorder()
	handler.ServeHTTP(got, httptest.NewRequest("GET", "/v1/requests/"+fixture.ID, nil))
	var result struct {
		State   string
		Answers []blockchainAnswer
	}
	if got.Code != http.StatusOK || json.Unmarshal(got.Body.Bytes(), &result) != nil ||
		result.State != "answered" || len(result.Answers) != 1 {
		t.Fatalf("GET returned %d %s", got.Code, got.Body)
	}
	if result.Answers[0].TransactionID != fixture.AnswerID || result.Answers[0].EscrowKey != fixture.Escrow ||
		result.Answers[0].EncryptedBody != fixture.Encrypted {
		t.Fatal("relay altered the native encrypted answer")
	}

	catalog := httptest.NewRecorder()
	handler.ServeHTTP(catalog, httptest.NewRequest("GET", "/v1/models", nil))
	if catalog.Code != http.StatusOK || bytes.Count(catalog.Body.Bytes(), []byte(`"eligible_miners":1`)) != 1 {
		t.Fatalf("catalog returned %d %s", catalog.Code, catalog.Body)
	}
	invalidSubnet := bytes.Replace(fixture.Submit, []byte(aiRequestSubnet), []byte(aiResponseSubnet), 1)
	if res := submit(invalidSubnet); res.Code != http.StatusBadRequest || rpc.targets != 2 {
		t.Fatalf("unexpected forwarding of a non-inference request: %d %s", res.Code, res.Body)
	}
	wrongNetwork := bytes.Replace(fixture.Submit, []byte("mainnet"), []byte("testnet-10"), 1)
	if res := submit(wrongNetwork); res.Code != http.StatusBadRequest || rpc.targets != 2 {
		t.Fatalf("unexpected cross-network forwarding: %d %s", res.Code, res.Body)
	}
}

func TestModelCatalogSwitchesAtH18(t *testing.T) {
	for _, test := range []struct {
		network    string
		activation uint64
		gate       uint64
	}{{"mainnet", 140_115_000, 171_205_000}, {"testnet-10", 1, 3_000}} {
		t.Run(test.network, func(t *testing.T) {
			rpc := &replay{network: test.network, daa: test.gate - 1}
			s := &server{rpc: rpc, network: test.network, activation: test.activation, inFlight: make(chan struct{}, 4)}
			read := func(wantCount int, wantDAA uint64) []model {
				t.Helper()
				reply := httptest.NewRecorder()
				s.routes().ServeHTTP(reply, httptest.NewRequest("GET", "/v1/models", nil))
				var catalog struct {
					Models []model `json:"models"`
					DAA    uint64  `json:"virtual_daa_score"`
				}
				if reply.Code != 200 || json.Unmarshal(reply.Body.Bytes(), &catalog) != nil || len(catalog.Models) != wantCount || catalog.DAA != wantDAA {
					t.Fatalf("catalog: %d %s", reply.Code, reply.Body)
				}
				return catalog.Models
			}
			if old := read(5, test.gate-1)[0]; old.Kind != chatModel || old.ID != legacyModels[0].ID || old.EligibleMiners != 1 {
				t.Fatalf("pre-H18 catalog: %+v", old)
			}
			rpc.providersDAA = test.gate // The provider snapshot may cross the gate after getServerInfo.
			list := read(8, test.gate)
			costs := []uint64{80_000_000, 130_000_000, 180_000_000, 230_000_000, 280_000_000, 305_000_000, 330_000_000, 430_000_000}
			for tier, actual := range list {
				kind := chatModel
				if tier < 2 {
					kind = decisionModel
				}
				if actual.Tier != tier || actual.Kind != kind || actual.Cost != costs[tier] || actual.Fee != minimumFee {
					t.Fatalf("H18 tier %d: %+v", tier, actual)
				}
			}
			if list[0].EligibleMiners != 1 || list[1].EligibleMiners != 0 {
				t.Fatalf("unexpected provider counts: %+v", list)
			}
		})
	}
}

func TestNativeH18DecisionSubmission(t *testing.T) {
	raw, err := os.ReadFile("testdata/h18-decision.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Submit    json.RawMessage
		ID        string
		Chain     json.RawMessage
		Encrypted string
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}
	registry, err := openRegistry(filepath.Join(t.TempDir(), "relay.db"), "mainnet", 32)
	if err != nil {
		t.Fatal(err)
	}
	defer registry.db.Close()
	rpc := &replay{txid: fixture.ID, chain: fixture.Chain, daa: 171_204_999}
	s := &server{rpc: rpc, network: "mainnet", activation: 140_115_000, registry: registry, inFlight: make(chan struct{}, 4)}
	api := s.routes()
	post := func(body []byte) *httptest.ResponseRecorder {
		reply := httptest.NewRecorder()
		api.ServeHTTP(reply, httptest.NewRequest("POST", "/v1/requests", bytes.NewReader(body)))
		return reply
	}
	if before := post(fixture.Submit); before.Code != http.StatusConflict || rpc.targets != 0 || rpc.tipReads != 0 {
		t.Fatalf("pre-H18 decision was not rejected before broadcast: %d %s", before.Code, before.Body)
	}
	rpc.daa++
	var invalid struct {
		Network     string      `json:"network"`
		Transaction transaction `json:"transaction"`
	}
	if err := json.Unmarshal(fixture.Submit, &invalid); err != nil {
		t.Fatal(err)
	}
	payload, err := hex.DecodeString(invalid.Transaction.Payload)
	if err != nil {
		t.Fatal(err)
	}
	binary.LittleEndian.PutUint32(payload[32:36], 1)
	invalid.Transaction.Payload = hex.EncodeToString(payload)
	bad, _ := json.Marshal(invalid)
	if res := post(bad); res.Code != http.StatusBadRequest || rpc.targets != 0 {
		t.Fatalf("decision with a token budget was forwarded: %d %s", res.Code, res.Body)
	}
	for _, state := range []string{"broadcast_unconfirmed", "submitted"} {
		res := post(fixture.Submit)
		if res.Code != http.StatusAccepted || !strings.Contains(res.Body.String(), `"state":"`+state+`"`) || res.Header().Get("Location") != "/v1/requests/"+fixture.ID {
			t.Fatalf("submission: %d %s", res.Code, res.Body)
		}
	}
	reply := httptest.NewRecorder()
	api.ServeHTTP(reply, httptest.NewRequest("GET", "/v1/requests/"+fixture.ID, nil))
	if reply.Code != 200 || !strings.Contains(reply.Body.String(), fixture.Encrypted) {
		t.Fatalf("decision response relay: %d %s", reply.Code, reply.Body)
	}
}

func TestReorgDropsAnOrphanedAnswer(t *testing.T) {
	previousBlock := strings.Repeat("a", 64)
	request := &record{
		ID: strings.Repeat("b", 64), Cursor: previousBlock, ConfirmedIn: previousBlock,
		Answers: []blockchainAnswer{{AcceptingBlock: previousBlock}}, Submitted: true, Created: time.Now(),
	}
	if err := applyBatch(request, chainBatch{Removed: []string{previousBlock}}); err != nil {
		t.Fatal(err)
	}
	if request.ConfirmedIn != "" || len(request.Answers) != 0 || !request.Submitted {
		t.Fatal("the answer and confirmation should follow the accepted chain")
	}
}
