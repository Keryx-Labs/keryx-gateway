package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strings"

	"golang.org/x/crypto/blake2b"
)

const (
	aiRequestSubnet  = "0300000000000000000000000000000000000000"
	aiResponseSubnet = "0400000000000000000000000000000000000000"
	aiPartSubnet     = "0700000000000000000000000000000000000000"
	vaultScript      = "00006a0761697661756c74"
	minimumFee       = 30_000_000
	chatModel        = "chat"
	decisionModel    = "decision"

	maxRequestPayload = 131_072
	maxAnswerBody     = 112 * 1024
	promptPartLen     = 32 * 1024
	maxPromptParts    = 64

	// Pricing from First Contact, as in keryx-node v1.7.0.
	rateUnitsPerUSD   = 10_000_000_000
	minPricedTokens   = 1_000
	answerPriceFactor = 6
	listedAnswer      = 256
)

var envelopeMagic = []byte{0, 'K', 'X', 'P'}

type model struct {
	Tier           int    `json:"tier"`
	Name           string `json:"name"`
	ID             string `json:"model_id"`
	Kind           string `json:"kind"`
	Reward         uint64 `json:"reward_sompi"`
	Fee            uint64 `json:"fee_sompi"`
	Cost           uint64 `json:"cost_sompi"`
	EligibleMiners int    `json:"eligible_miners"`
	// From First Contact: 1e-8 USD per 1 000 prompt tokens. Zero for a flat price.
	Price uint64 `json:"-"`
	// The same price per million prompt tokens, in USD.
	PriceUSD float64 `json:"usd_per_million_prompt_tokens,omitempty"`
}

// quote is the reward and fee, in sompi, of a request of `units` prompt tokens at `rate`.
func (m model) quote(units, rate uint64) (uint64, uint64) {
	price := (m.Price*units*(rateUnitsPerUSD/1_000) + rate - 1) / rate
	fee := (price + 9) / 10
	return price - fee, fee
}

// list prices the smallest prompt with a short answer.
func (m model) list(rate uint64) model {
	units := uint64(minPricedTokens)
	if m.Kind == chatModel {
		units += listedAnswer * answerPriceFactor
	}
	m.Reward, m.Fee = m.quote(units, rate)
	m.PriceUSD = float64(m.Price) / 100_000
	return m
}

// Match service_tiers and the flat reward tables in keryx-node v1.6.9-PoM.
var legacyModels = []model{
	{Tier: 0, Name: "Qwen3.5-9B", ID: "bd34568cd89f5f19c6c3a6e1a61b929bc868709409eaad8e672d85f3c1eb5710", Kind: chatModel, Reward: 50_000_000},
	{Tier: 1, Name: "GLM-4-9B", ID: "fa2f13be0850e26c5ce86c7ac79da85e300c1da8b3290f9a18d47105f1f2140a", Kind: chatModel, Reward: 100_000_000},
	{Tier: 2, Name: "Gemma-4-12B", ID: "399984045600f7d58d1b2cf01e6a4bf466fa15c7ac31bd0dd1a71e003b617cc6", Kind: chatModel, Reward: 150_000_000},
	{Tier: 3, Name: "Qwen3.8-27B", ID: "73740b443bdc00afda5fa34eb9999d3fea77dcc3f6de238fab701394cdc96fb3", Kind: chatModel, Reward: 200_000_000},
	{Tier: 4, Name: "Kimi-Linear-48B", ID: "3dc09358ad75c6ef0c9c86ee4f47c4d6acda961fecbd0e4f9cf55e8f0fdffddb", Kind: chatModel, Reward: 250_000_000},
}

var h18Models = []model{
	{Tier: 0, Name: "Kev-4B", ID: "d32575e61af49d71fa6c310f6d6befe1fe4ba9e384bc03a16181940e5ceb5251", Kind: decisionModel, Reward: 50_000_000},
	{Tier: 1, Name: "GLiDE-9B", ID: "d5a0880f9f329233f2e21dcf1dc9cc4381048003200961bb9c47cd67995f7181", Kind: decisionModel, Reward: 100_000_000},
	{Tier: 2, Name: "Gemma-4-26B-A4B", ID: "01e32fef397f94ef3e0472720fad5a56dc3959529d104a354aaeb39b84e0b5f0", Kind: chatModel, Reward: 150_000_000},
	{Tier: 3, Name: "Inkling-2-Mini", ID: "2a75de62c385b4e13408077f387d1c096188f64829e3cec431a928be5445ad8a", Kind: chatModel, Reward: 200_000_000},
	{Tier: 4, Name: "Qwen3.8-27B TURBO", ID: "7b14b0b4aac301692a393d5c0746a8b73cc550d1fb5fde4aa99fe945bb267c15", Kind: chatModel, Reward: 250_000_000},
	{Tier: 5, Name: "Ling-3.2-air", ID: "750e12bed07fd6c4975f67067a8dfd3cc356b42a4ea70a7c3618f1baa9f82931", Kind: chatModel, Reward: 275_000_000},
	{Tier: 6, Name: "GLM-5.3-Flash", ID: "3660760659df7f1726c047de0b305462dcd4b22911622c03beee10cd29469967", Kind: chatModel, Reward: 300_000_000},
	{Tier: 7, Name: "DeepSeek-V4.1-Flash", ID: "5b58145dacfc8565254f256ba00e9ee991d99958aeb133876768b13776ccbd75", Kind: chatModel, Reward: 400_000_000},
}

var h19Models = []model{
	{Tier: 0, Name: "Kev-4B", ID: "d32575e61af49d71fa6c310f6d6befe1fe4ba9e384bc03a16181940e5ceb5251", Kind: decisionModel, Price: 500},
	{Tier: 1, Name: "GLiDE-9B", ID: "d5a0880f9f329233f2e21dcf1dc9cc4381048003200961bb9c47cd67995f7181", Kind: decisionModel, Price: 800},
	{Tier: 2, Name: "Gemma-4-26B-A4B", ID: "6cff8b8ada1290d69d8ca16402acde294ac456aa9cff9f92cf6102484c6aeaaa", Kind: chatModel, Price: 1_000},
	{Tier: 3, Name: "Cerno-27B", ID: "f55836732daa1f6ae8306806219c87ff05ee276315a06b25f3e89804425c612a", Kind: decisionModel, Price: 1_300},
	{Tier: 4, Name: "Inkling-2-Mini", ID: "0e30982fcbbdca3b388296e912fac562add3ea484aa2e5d29628f65fe014bdf2", Kind: chatModel, Price: 1_600},
	{Tier: 5, Name: "Qwen4-35B-A3B", ID: "24b29f5768b34e653c2293c92f985334ba004ac50942451f1963c394896def2d", Kind: chatModel, Price: 1_700},
	{Tier: 6, Name: "Ling-3.2-air", ID: "750e12bed07fd6c4975f67067a8dfd3cc356b42a4ea70a7c3618f1baa9f82931", Kind: chatModel, Price: 1_900},
	{Tier: 7, Name: "GLM-5.3-Flash", ID: "3660760659df7f1726c047de0b305462dcd4b22911622c03beee10cd29469967", Kind: chatModel, Price: 2_200},
	{Tier: 8, Name: "DeepSeek-V4.1-Flash-1214", ID: "e85304ced8a86a049989922ad49b0ad2ddd552291660af6735c02be373201d67", Kind: chatModel, Price: 2_500},
}

func modelsAt(network string, daa uint64) []model {
	switch {
	case (network == "mainnet" && daa >= 189_350_000) || (network == "testnet-10" && daa >= 3_000):
		return h19Models
	case (network == "mainnet" && daa >= 171_205_000) || network == "testnet-10":
		return h18Models
	}
	return legacyModels
}

func findModel(models []model, id string) (model, bool) {
	for _, candidate := range models {
		if candidate.ID == id {
			return candidate, true
		}
	}
	return model{}, false
}

type outpoint struct {
	TransactionID string `json:"transactionId"`
	Index         uint32 `json:"index"`
}

type txInput struct {
	Outpoint        outpoint `json:"previousOutpoint"`
	SignatureScript string   `json:"signatureScript"`
	Sequence        uint64   `json:"sequence"`
	SigOpCount      uint8    `json:"sigOpCount"`
}

type txOutput struct {
	Value           uint64 `json:"value"`
	ScriptPublicKey string `json:"scriptPublicKey"`
}

type transaction struct {
	Version      uint16     `json:"version"`
	Inputs       []txInput  `json:"inputs"`
	Outputs      []txOutput `json:"outputs"`
	LockTime     uint64     `json:"lockTime"`
	SubnetworkID string     `json:"subnetworkId"`
	Gas          uint64     `json:"gas"`
	Payload      string     `json:"payload"`
	Mass         uint64     `json:"mass"`
}

func hashText(value string) bool {
	_, err := hex.DecodeString(value)
	return len(value) == 64 && err == nil && strings.ToLower(value) == value
}

type validatedRequest struct {
	ID      string
	ModelID string
}

// partTransaction carries slice `index` of the sealed prompt of request `id`.
func partTransaction(id string, index int, data []byte) transaction {
	return transaction{Inputs: []txInput{}, Outputs: []txOutput{}, SubnetworkID: aiPartSubnet, Payload: fmt.Sprintf("%s%02x%x", id, index, data)}
}

// checkParts compares the parts with the length and hashes the envelope commits to.
func checkParts(split []byte, parts [][]byte) error {
	if len(split) < 4 {
		return errors.New("invalid prompt part list")
	}
	size, hashes := int(binary.LittleEndian.Uint32(split)), split[4:]
	count := (size + promptPartLen - 1) / promptPartLen
	if size <= 16 || count > maxPromptParts || len(hashes) != 32*count || len(parts) != count {
		return errors.New("the prompt parts do not match the request")
	}
	for index, part := range parts {
		want := promptPartLen
		if index == count-1 {
			want = size - promptPartLen*(count-1)
		}
		if hash := sha256.Sum256(part); len(part) != want || !bytes.Equal(hash[:], hashes[32*index:32*index+32]) {
			return errors.New("the prompt parts do not match the request")
		}
	}
	return nil
}

// Validate the envelope and every known lineup before looking up an existing submission. The node
// checks the price of a request that announces its prompt tokens.
func (tx transaction) validateRequest(parts [][]byte) (validatedRequest, error) {
	if tx.SubnetworkID != aiRequestSubnet || tx.Version != 0 || tx.Gas != 0 {
		return validatedRequest{}, errors.New("expected a signed Keryx AiRequest (subnet 03)")
	}
	if len(tx.Inputs) < 1 || len(tx.Inputs) > 32 || len(tx.Outputs) != 2 {
		return validatedRequest{}, errors.New("expected 1 to 32 signed inputs, one change output and one vault output")
	}
	payload, err := hex.DecodeString(tx.Payload)
	if err != nil || len(payload) > maxRequestPayload || len(payload) < 52+51+80+16 {
		return validatedRequest{}, errors.New("invalid AiRequest payload")
	}
	fee := binary.LittleEndian.Uint64(payload[44:52])
	reward := binary.LittleEndian.Uint64(payload[36:44])
	tokens := binary.LittleEndian.Uint32(payload[32:36])
	envelope := payload[52:]
	if !bytes.HasPrefix(envelope, envelopeMagic) || envelope[4] < 1 || envelope[4] > 3 {
		return validatedRequest{}, errors.New("expected an encrypted AiRequest envelope")
	}
	version := envelope[4]
	if tokens > 4096 || fee == 0 || reward == 0 || (version == 1 && fee < minimumFee) ||
		tx.Outputs[0].Value == 0 || tx.Outputs[1].Value != reward ||
		strings.ToLower(tx.Outputs[1].ScriptPublicKey) != vaultScript {
		return validatedRequest{}, errors.New("invalid request limits, fee or inference vault")
	}
	modelID := hex.EncodeToString(payload[:32])
	var selected model
	matched := false
	if version > 1 {
		selected, matched = findModel(h19Models, modelID)
	} else if selected, matched = findModel(h18Models, modelID); !matched {
		selected, matched = findModel(legacyModels, modelID)
	}
	if !matched || reward < selected.Reward {
		return validatedRequest{}, errors.New("unsupported model or reward below the model minimum")
	}
	if (selected.Kind == decisionModel) != (tokens == 0) {
		return validatedRequest{}, errors.New("decision models require zero max_tokens and chat models require a positive limit")
	}
	recipients := int(envelope[50])
	if (envelope[5] != 2 && envelope[5] != 3) ||
		recipients < 1 || recipients > 128 || len(envelope) < 51+80*recipients+16 {
		return validatedRequest{}, errors.New("expected an encrypted AiRequest envelope")
	}
	for index := 1; index < recipients; index++ {
		offset := 51 + 80*index
		if bytes.Compare(envelope[offset-80:offset-48], envelope[offset:offset+32]) >= 0 {
			return validatedRequest{}, errors.New("invalid responder order")
		}
	}
	sealed := envelope[51+80*recipients:]
	if version > 1 && (len(sealed) < 4+16 || binary.LittleEndian.Uint32(sealed) == 0) {
		return validatedRequest{}, errors.New("invalid prompt size")
	}
	if version == 3 {
		if err := checkParts(sealed[4:], parts); err != nil {
			return validatedRequest{}, err
		}
	} else if len(parts) != 0 {
		return validatedRequest{}, errors.New("this request takes no prompt parts")
	}
	id, err := tx.id(payload)
	return validatedRequest{ID: id, ModelID: modelID}, err
}

// Signatures, sigop counts and mass are excluded from TransactionID. The node independently
// checks the ID and signatures.
func (tx transaction) id(payload []byte) (string, error) {
	le := binary.LittleEndian
	data := le.AppendUint16(nil, tx.Version)
	data = le.AppendUint64(data, uint64(len(tx.Inputs)))
	seen := make(map[outpoint]struct{}, len(tx.Inputs))
	for _, input := range tx.Inputs {
		if !hashText(input.Outpoint.TransactionID) {
			return "", errors.New("invalid input transaction ID")
		}
		if _, duplicate := seen[input.Outpoint]; duplicate {
			return "", errors.New("duplicate input")
		}
		seen[input.Outpoint] = struct{}{}
		signature, err := hex.DecodeString(input.SignatureScript)
		if err != nil || len(signature) == 0 || len(signature) > 2048 {
			return "", errors.New("expected a signed input")
		}
		data, _ = hex.AppendDecode(data, []byte(input.Outpoint.TransactionID))
		data = le.AppendUint32(data, input.Outpoint.Index)
		data = le.AppendUint64(data, 0)
		data = le.AppendUint64(data, input.Sequence)
	}
	data = le.AppendUint64(data, uint64(len(tx.Outputs)))
	for _, output := range tx.Outputs {
		script, err := hex.DecodeString(output.ScriptPublicKey)
		if err != nil || len(script) < 3 || len(script) > 2048 {
			return "", errors.New("invalid output script")
		}
		data = le.AppendUint64(data, output.Value)
		data = le.AppendUint16(data, binary.BigEndian.Uint16(script[:2]))
		data = le.AppendUint64(data, uint64(len(script)-2))
		data = append(data, script[2:]...)
	}
	data = le.AppendUint64(data, tx.LockTime)
	subnet, err := hex.DecodeString(tx.SubnetworkID)
	if err != nil || len(subnet) != 20 {
		return "", errors.New("invalid subnetwork")
	}
	data = append(data, subnet...)
	data = le.AppendUint64(data, tx.Gas)
	data = le.AppendUint64(data, uint64(len(payload)))
	data = append(data, payload...)
	hasher, err := blake2b.New256([]byte("TransactionID"))
	if err != nil {
		return "", err
	}
	hasher.Write(data)
	return hex.EncodeToString(hasher.Sum(nil)), nil
}

type blockchainAnswer struct {
	TransactionID  string `json:"transaction_id"`
	AcceptingBlock string `json:"accepting_block"`
	EscrowKey      string `json:"escrow_key"`
	EncryptedBody  string `json:"encrypted_body"`
	ReportedTokens uint32 `json:"reported_tokens"`
}

// The outer V2 AiResponse carries the request ID, signer, and a private-body extension.
func parseAnswer(payload json.RawMessage, txid, block string) (string, blockchainAnswer, error) {
	var data []byte
	if len(payload) > 0 && payload[0] == '"' {
		var encoded string
		if err := json.Unmarshal(payload, &encoded); err != nil {
			return "", blockchainAnswer{}, err
		}
		var err error
		data, err = hex.DecodeString(encoded)
		if err != nil {
			return "", blockchainAnswer{}, err
		}
	} else if err := json.Unmarshal(payload, &data); err != nil {
		return "", blockchainAnswer{}, err
	}
	if len(data) < 179 || data[174] != 0x80 {
		return "", blockchainAnswer{}, errors.New("missing private AiResponse body")
	}
	encryptedSize := int(binary.LittleEndian.Uint32(data[175:179]))
	if encryptedSize < 33 || encryptedSize > maxAnswerBody || encryptedSize > len(data)-179 {
		return "", blockchainAnswer{}, fmt.Errorf("invalid AiResponse body size %d", encryptedSize)
	}
	body := data[179 : 179+encryptedSize]
	if !bytes.HasPrefix(body, envelopeMagic) {
		return "", blockchainAnswer{}, errors.New("invalid AiResponse envelope")
	}
	return hex.EncodeToString(data[:32]), blockchainAnswer{
		TransactionID: txid, AcceptingBlock: block, EscrowKey: hex.EncodeToString(data[78:110]),
		EncryptedBody: hex.EncodeToString(body), ReportedTokens: binary.LittleEndian.Uint32(data[74:78]),
	}, nil
}
