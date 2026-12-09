package ai

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"sort"
	"strings"

	anthropic "github.com/anthropics/anthropic-sdk-go"
	"github.com/anthropics/anthropic-sdk-go/option"
	"github.com/anthropics/anthropic-sdk-go/packages/param"
	"github.com/anthropics/anthropic-sdk-go/packages/ssestream"
	openai "github.com/sashabaranov/go-openai"
)

type AnthropicProvider struct {
	client anthropic.Client
}

func NewAnthropicProvider(apiKey string) *AnthropicProvider {
	return NewAnthropicProviderWithBaseURL(apiKey, "")
}

// NewAnthropicProviderWithBaseURL builds a provider against a custom API base
// URL (proxies / gateways serving Anthropic-compatible endpoints). An empty
// baseURL uses the SDK default (api.anthropic.com).
func NewAnthropicProviderWithBaseURL(apiKey, baseURL string) *AnthropicProvider {
	opts := []option.RequestOption{option.WithAPIKey(apiKey)}
	if baseURL != "" {
		opts = append(opts, option.WithBaseURL(baseURL))
	}
	return &AnthropicProvider{
		client: anthropic.NewClient(opts...),
	}
}

func (p *AnthropicProvider) Name() string { return "anthropic" }

func (p *AnthropicProvider) CreateChatCompletion(ctx context.Context, req openai.ChatCompletionRequest) (openai.ChatCompletionResponse, error) {
	params := p.convertRequest(req)
	msg, err := p.client.Messages.New(ctx, params)
	if err != nil {
		return openai.ChatCompletionResponse{}, fmt.Errorf("anthropic: %w", err)
	}
	return p.convertResponse(msg, req.Model), nil
}

func (p *AnthropicProvider) CreateChatCompletionStream(ctx context.Context, req openai.ChatCompletionRequest) (ChatStream, error) {
	params := p.convertRequest(req)
	stream := p.client.Messages.NewStreaming(ctx, params)
	return &anthropicStream{stream: stream}, nil
}

// fallbackAnthropicModels is used only when the live /v1/models query fails
// (offline, older endpoint without the models API, etc.).
var fallbackAnthropicModels = []string{
	"claude-sonnet-4-20250514",
	"claude-haiku-4-20250414",
	"claude-opus-4-20250514",
	"claude-3-5-sonnet-20241022",
	"claude-3-5-haiku-20241022",
}

func (p *AnthropicProvider) ListModels(ctx context.Context) ([]string, error) {
	// Query the live /v1/models endpoint so the list reflects what the
	// configured key/endpoint actually serves (custom gateways included),
	// instead of a stale hardcoded set that 404s on request.
	var ids []string
	iter := p.client.Models.ListAutoPaging(ctx, anthropic.ModelListParams{
		Limit: anthropic.Int(1000),
	})
	for iter.Next() {
		if id := iter.Current().ID; id != "" {
			ids = append(ids, id)
		}
	}
	if err := iter.Err(); err != nil {
		// Endpoint unreachable or lacks the models API — degrade gracefully.
		fallback := append([]string(nil), fallbackAnthropicModels...)
		sort.Strings(fallback)
		return fallback, nil
	}
	if len(ids) == 0 {
		fallback := append([]string(nil), fallbackAnthropicModels...)
		sort.Strings(fallback)
		return fallback, nil
	}
	sort.Strings(ids)
	return ids, nil
}

func (p *AnthropicProvider) convertRequest(req openai.ChatCompletionRequest) anthropic.MessageNewParams {
	var system []anthropic.TextBlockParam
	var messages []anthropic.MessageParam

	for _, msg := range req.Messages {
		switch msg.Role {
		case "system":
			system = append(system, anthropic.TextBlockParam{Text: msg.Content})
		case "user":
			messages = append(messages, anthropic.NewUserMessage(anthropic.NewTextBlock(msg.Content)))
		case "assistant":
			var blocks []anthropic.ContentBlockParamUnion
			if msg.Content != "" {
				blocks = append(blocks, anthropic.NewTextBlock(msg.Content))
			}
			for _, tc := range msg.ToolCalls {
				input := map[string]any{}
				if tc.Function.Arguments != "" {
					_ = json.Unmarshal([]byte(tc.Function.Arguments), &input)
				}
				blocks = append(blocks, anthropic.NewToolUseBlock(tc.ID, input, tc.Function.Name))
			}
			if len(blocks) > 0 {
				messages = append(messages, anthropic.NewAssistantMessage(blocks...))
			}
		case "tool":
			messages = append(messages, anthropic.NewUserMessage(
				anthropic.NewToolResultBlock(msg.ToolCallID, msg.Content, false),
			))
		}
	}

	maxTokens := int64(req.MaxTokens)
	if maxTokens <= 0 {
		maxTokens = 4096
	}

	params := anthropic.MessageNewParams{
		Model:     anthropic.Model(req.Model),
		MaxTokens: maxTokens,
		Messages:  messages,
		System:    system,
	}

	if req.Temperature > 0 {
		params.Temperature = param.NewOpt(float64(req.Temperature))
	}

	// Reasoning effort → Anthropic OutputConfig.Effort. Anthropic has no
	// "minimal" tier, so it maps to "low"; other tiers pass through 1:1.
	if eff := anthropicEffort(req.ReasoningEffort); eff != "" {
		params.OutputConfig = anthropic.OutputConfigParam{Effort: eff}
	}

	if len(req.Tools) > 0 {
		for _, t := range req.Tools {
			if t.Function == nil {
				continue
			}
			paramsMap, _ := t.Function.Parameters.(map[string]any)
			var props any
			var required []string
			if paramsMap != nil {
				props = paramsMap["properties"]
				if reqSlice, ok := paramsMap["required"].([]string); ok {
					required = reqSlice
				} else if reqAny, ok := paramsMap["required"].([]any); ok {
					for _, r := range reqAny {
						if s, ok := r.(string); ok {
							required = append(required, s)
						}
					}
				}
			}

			tool := anthropic.ToolParam{
				Name: t.Function.Name,
				InputSchema: anthropic.ToolInputSchemaParam{
					Properties: props,
					Required:   required,
				},
			}
			if t.Function.Description != "" {
				tool.Description = param.NewOpt(t.Function.Description)
			}
			params.Tools = append(params.Tools, anthropic.ToolUnionParam{OfTool: &tool})
		}
	}

	return params
}

// anthropicEffort maps the canonical reasoning-effort setting to Anthropic's
// OutputConfig effort tier, returning "" when effort is unset/none.
func anthropicEffort(effort string) anthropic.OutputConfigEffort {
	switch strings.ToLower(strings.TrimSpace(effort)) {
	case "minimal", "low":
		return anthropic.OutputConfigEffortLow
	case "medium":
		return anthropic.OutputConfigEffortMedium
	case "high":
		return anthropic.OutputConfigEffortHigh
	case "max":
		return anthropic.OutputConfigEffortMax
	default:
		return ""
	}
}

func (p *AnthropicProvider) convertResponse(msg *anthropic.Message, model string) openai.ChatCompletionResponse {
	var content string
	var toolCalls []openai.ToolCall

	for _, block := range msg.Content {
		switch block.Type {
		case "text":
			content += block.Text
		case "tool_use":
			tu := block.AsToolUse()
			args, _ := json.Marshal(tu.Input)
			toolCalls = append(toolCalls, openai.ToolCall{
				ID:   tu.ID,
				Type: openai.ToolTypeFunction,
				Function: openai.FunctionCall{
					Name:      tu.Name,
					Arguments: string(args),
				},
			})
		}
	}

	return openai.ChatCompletionResponse{
		Model: model,
		Choices: []openai.ChatCompletionChoice{{
			Message: openai.ChatCompletionMessage{
				Role:      openai.ChatMessageRoleAssistant,
				Content:   content,
				ToolCalls: toolCalls,
			},
		}},
		Usage: openai.Usage{
			PromptTokens:     int(msg.Usage.InputTokens),
			CompletionTokens: int(msg.Usage.OutputTokens),
		},
	}
}

type anthropicStream struct {
	stream      *ssestream.Stream[anthropic.MessageStreamEventUnion]
	toolCalls   map[int]*openai.ToolCall
	toolInputs  map[int]*strings.Builder
	inputTokens int
}

func (s *anthropicStream) Recv() (ChatStreamEvent, error) {
	if s.toolCalls == nil {
		s.toolCalls = make(map[int]*openai.ToolCall)
		s.toolInputs = make(map[int]*strings.Builder)
	}

	for s.stream.Next() {
		evt := s.stream.Current()
		switch evt.Type {
		case "message_start":
			msg := evt.AsMessageStart()
			s.inputTokens = int(msg.Message.Usage.InputTokens)
			continue

		case "content_block_start":
			cbs := evt.AsContentBlockStart()
			idx := int(cbs.Index)
			if cbs.ContentBlock.Type == "tool_use" {
				tu := cbs.ContentBlock.AsToolUse()
				// Index MUST be set: the runner's mergeToolCalls keys tool
				// calls by ToolCall.Index and falls back to slice position
				// (always 0 here, since each block is emitted as its own
				// single-element event) when Index is nil — which collapses
				// every Claude tool call in a turn into one corrupted call.
				callIdx := idx
				s.toolCalls[idx] = &openai.ToolCall{
					Index: &callIdx,
					ID:    tu.ID,
					Type:  openai.ToolTypeFunction,
					Function: openai.FunctionCall{
						Name: tu.Name,
					},
				}
				s.toolInputs[idx] = &strings.Builder{}
			}
			continue

		case "content_block_delta":
			cbd := evt.AsContentBlockDelta()
			idx := int(cbd.Index)
			switch cbd.Delta.Type {
			case "text_delta":
				return ChatStreamEvent{Content: cbd.Delta.Text}, nil
			case "thinking_delta":
				return ChatStreamEvent{ReasoningContent: cbd.Delta.Thinking}, nil
			case "input_json_delta":
				if sb, ok := s.toolInputs[idx]; ok {
					sb.WriteString(cbd.Delta.PartialJSON)
				}
			}
			continue

		case "content_block_stop":
			idx := int(evt.Index)
			if tc, ok := s.toolCalls[idx]; ok {
				if sb, ok := s.toolInputs[idx]; ok {
					if args := sb.String(); args != "" {
						tc.Function.Arguments = args
					} else {
						tc.Function.Arguments = "{}"
					}
				}
				calls := []openai.ToolCall{*tc}
				delete(s.toolCalls, idx)
				delete(s.toolInputs, idx)
				return ChatStreamEvent{ToolCalls: calls}, nil
			}
			continue

		case "message_delta":
			md := evt.AsMessageDelta()
			return ChatStreamEvent{
				Usage: &openai.Usage{
					PromptTokens:     s.inputTokens,
					CompletionTokens: int(md.Usage.OutputTokens),
				},
			}, nil

		case "message_stop":
			if calls := s.flushPendingToolCalls(); len(calls) > 0 {
				return ChatStreamEvent{ToolCalls: calls}, nil
			}
			return ChatStreamEvent{}, io.EOF
		}
	}

	if err := s.stream.Err(); err != nil {
		return ChatStreamEvent{}, err
	}
	if calls := s.flushPendingToolCalls(); len(calls) > 0 {
		return ChatStreamEvent{ToolCalls: calls}, nil
	}
	return ChatStreamEvent{}, io.EOF
}

// flushPendingToolCalls finalizes any tool_use blocks that were started but
// never closed — which happens when the stream ends mid-generation because
// max_tokens was hit. Without this, an interrupted write_file/edit_file is
// silently dropped and the turn ends empty ("the agent did nothing"). By
// returning the (possibly partial) arguments, the runner surfaces a parse
// error the model can recover from instead of vanishing.
func (s *anthropicStream) flushPendingToolCalls() []openai.ToolCall {
	if len(s.toolCalls) == 0 {
		return nil
	}
	indexes := make([]int, 0, len(s.toolCalls))
	for idx := range s.toolCalls {
		indexes = append(indexes, idx)
	}
	sort.Ints(indexes)
	calls := make([]openai.ToolCall, 0, len(indexes))
	for _, idx := range indexes {
		tc := s.toolCalls[idx]
		if sb, ok := s.toolInputs[idx]; ok {
			args := sb.String()
			if args == "" {
				args = "{}"
			}
			tc.Function.Arguments = args
		}
		calls = append(calls, *tc)
	}
	s.toolCalls = nil
	s.toolInputs = nil
	return calls
}

func (s *anthropicStream) Close() {
	s.stream.Close()
}
