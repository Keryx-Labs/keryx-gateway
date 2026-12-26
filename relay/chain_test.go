package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"testing"
)

// mergedNode serves one chain block whose accepted transactions sit in merged blocks only.
type mergedNode struct {
	blues, reds []string
}

func (n *mergedNode) call(_ context.Context, method string, params any, result any) error {
	send := func(value any) error {
		raw, _ := json.Marshal(value)
		return json.Unmarshal(raw, result)
	}
	tx := func(block string) map[string]any {
		return map[string]any{"verboseData": map[string]any{"transactionId": "tx-" + block}}
	}
	switch method {
	case "getVirtualChainFromBlock":
		var ids []string
		for _, block := range append(append([]string{}, n.blues...), n.reds...) {
			ids = append(ids, "tx-"+block)
		}
		return send(map[string]any{
			"addedChainBlockHashes":  []string{"chain"},
			"acceptedTransactionIds": []any{map[string]any{"acceptingBlockHash": "chain", "acceptedTransactionIds": ids}},
		})
	case "getBlocks":
		return send(map[string]any{"blockHashes": []string{"cursor"}, "blocks": []any{map[string]any{}}})
	case "getBlock":
		hash := params.(map[string]any)["hash"].(string)
		if hash == "chain" {
			return send(map[string]any{"block": map[string]any{"verboseData": map[string]any{
				"mergeSetBluesHashes": n.blues, "mergeSetRedsHashes": n.reds,
			}}})
		}
		return send(map[string]any{"block": map[string]any{"transactions": []any{tx(hash)}}})
	}
	return errors.New("unexpected call " + method)
}

func TestFetchChainReadsTheWholeMergeset(t *testing.T) {
	var many []string
	for i := range 2 * maxMergesetLookups {
		many = append(many, fmt.Sprintf("blue-%d", i))
	}
	for name, node := range map[string]*mergedNode{
		"accepted from a red block": {blues: []string{"blue"}, reds: []string{"red"}},
		"large mergeset":            {blues: many},
	} {
		chain, err := fetchChain(context.Background(), node, "cursor")
		if err != nil {
			t.Fatal(name, err)
		}
		if len(chain.Added) != 1 || len(chain.Blocks[0].Transactions) != len(node.blues)+len(node.reds) {
			t.Fatalf("%s: the scan did not get past the block: %+v", name, chain)
		}
	}
}
