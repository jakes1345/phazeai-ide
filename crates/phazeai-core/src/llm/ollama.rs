use crate::error::PhazeError;
use crate::llm::traits::*;
use crate::tools::ToolDefinition;
use futures::channel::mpsc;
use ollama_rs::generation::chat::{
    ChatMessage as OllamaChatMessage, ChatMessageRequest, ChatToolCall, ChatToolFunction,
    MessageRole,
};
use ollama_rs::generation::images::Image;
use ollama_rs::generation::options::GenerationOptions;
use ollama_rs::generation::parameters::{KeepAlive, TimeUnit};
use ollama_rs::Ollama;
use serde_json::Value;

/// Client for local Ollama models using our forked ollama-rs with native tool calling.
pub struct OllamaClient {
    ollama: Ollama,
    model: String,
    base_url: String,
    num_ctx: Option<u32>,
    /// Whether a thinking model thinks first (`with_think`). Unset: the
    /// model's own default, which is on for Qwen3.5.
    think: Option<bool>,
}

/// How long Ollama keeps the model loaded after a request. Its default, five
/// minutes, unloads it during an ordinary pause, and the next request then
/// waits for the reload and processes the whole prompt again.
const KEEP_ALIVE_MINUTES: u64 = 30;

impl OllamaClient {
    pub fn new(model: impl Into<String>) -> Self {
        let base_url = "http://localhost:11434".to_string();
        let ollama = Ollama::try_new(&base_url).unwrap_or_else(|_| {
            // Keep startup resilient even if URL parsing behavior changes.
            // Default points to local Ollama on 127.0.0.1:11434.
            Ollama::default()
        });
        Self {
            ollama,
            model: model.into(),
            base_url,
            num_ctx: None,
            think: None,
        }
    }

    /// Turn a thinking model's thinking on or off. Off answers sooner and
    /// spends none of the context window on thinking, for short jobs.
    pub fn with_think(mut self, think: bool) -> Self {
        self.think = Some(think);
        self
    }

    /// Run the model with a `tokens` context window (`num_ctx`). The same
    /// value on every request, since a change makes Ollama reload the model.
    pub fn with_context_window(mut self, tokens: usize) -> Self {
        self.num_ctx = Some(tokens.min(u32::MAX as usize) as u32);
        self
    }

    /// A chat request with this client's model, window and keep-alive.
    fn request(&self, messages: &[Message], tools: &[ToolDefinition]) -> ChatMessageRequest {
        let mut request =
            ChatMessageRequest::new(self.model.clone(), Self::to_ollama_messages(messages))
                .keep_alive(KeepAlive::Until {
                    time: KEEP_ALIVE_MINUTES,
                    unit: TimeUnit::Minutes,
                });
        if let Some(num_ctx) = self.num_ctx {
            request = request.options(GenerationOptions::default().num_ctx(num_ctx));
        }
        if !tools.is_empty() {
            request = request.tools(Self::build_tool_defs(tools));
        }
        if let Some(think) = self.think {
            request = request.think(think);
        }
        request
    }

    /// Connect directly, ignoring proxies (for a server on this machine).
    /// Call after `with_base_url`, which builds a new connection.
    pub fn without_proxy(mut self) -> Self {
        self.ollama = self.ollama.without_proxy();
        self
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        let new_url = url.into();
        match Ollama::try_new(&new_url) {
            Ok(ollama) => {
                self.base_url = new_url;
                self.ollama = ollama;
            }
            Err(e) => {
                eprintln!(
                    "Warning: invalid Ollama URL '{}': {}, keeping previous URL",
                    new_url, e
                );
            }
        }
        self
    }

    /// Convert PhazeAI messages to ollama-rs ChatMessages.
    ///
    /// The thinking of an assistant turn goes back only after the last
    /// message the user wrote, in the tool loop under way: that is where
    /// Qwen's chat template keeps it, and earlier thinking would only fill
    /// the context window.
    fn to_ollama_messages(messages: &[Message]) -> Vec<OllamaChatMessage> {
        let loop_start = messages
            .iter()
            .rposition(|m| m.role == Role::User && m.tool_call_id.is_none());
        messages
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let mut msg = Self::to_ollama_message(m);
                if loop_start.is_none_or(|start| i > start) && m.role == Role::Assistant {
                    msg.thinking = m.reasoning.clone();
                }
                msg
            })
            .collect()
    }

    fn to_ollama_message(m: &Message) -> OllamaChatMessage {
        if m.tool_call_id.is_some() {
            // Tool result message
            OllamaChatMessage::tool(m.content.clone())
        } else if let Some(ref tool_calls) = m.tool_calls {
            // Assistant message with tool calls — send as assistant with content
            // The tool_calls are serialized via ChatMessage.tool_calls automatically
            let mut msg = OllamaChatMessage::assistant(m.content.clone());
            let tc_vec: Vec<ChatToolCall> = tool_calls
                .iter()
                .map(|tc| {
                    let args: Value = serde_json::from_str(&tc.function.arguments)
                        .unwrap_or(Value::Object(Default::default()));
                    ChatToolCall {
                        function: ChatToolFunction {
                            name: tc.function.name.clone(),
                            arguments: args,
                        },
                    }
                })
                .collect();
            msg.tool_calls = Some(tc_vec);
            msg
        } else {
            let role = match m.role {
                Role::User => MessageRole::User,
                Role::Assistant => MessageRole::Assistant,
                Role::System => MessageRole::System,
            };
            let msg = OllamaChatMessage::new(role, m.content.clone());
            if m.images.is_empty() {
                msg
            } else {
                msg.with_images(
                    m.images
                        .iter()
                        .map(|img| Image::from_base64(img.data.clone()))
                        .collect(),
                )
            }
        }
    }

    /// Build tool definitions JSON array from PhazeAI ToolDefinitions
    fn build_tool_defs(tools: &[ToolDefinition]) -> Vec<Value> {
        tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl LlmClient for OllamaClient {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<LlmResponse, PhazeError> {
        let request = self.request(messages, tools);

        let response = self
            .ollama
            .send_chat_messages(request)
            .await
            .map_err(|e| PhazeError::Llm(format!("Ollama chat error: {e}")))?;

        let chat_msg = response
            .message
            .unwrap_or_else(|| OllamaChatMessage::assistant(String::new()));

        let content = chat_msg.content.clone();

        // Convert tool calls from ollama-rs types to PhazeAI types
        let tool_calls: Vec<ToolCall> = chat_msg
            .tool_calls
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(i, tc)| ToolCall {
                id: format!("ollama_tool_{}", i),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: tc.function.name.clone(),
                    arguments: serde_json::to_string(&tc.function.arguments).unwrap_or_default(),
                },
            })
            .collect();

        let message = if tool_calls.is_empty() {
            Message::assistant(content)
        } else {
            Message::assistant_with_tools(content, tool_calls)
        }
        .with_reasoning(chat_msg.thinking.unwrap_or_default());

        // Extract usage from final_data. Ollama reports no cache count:
        // `prompt_eval_count` is the prompt tokens it evaluated, so a prefix it
        // kept from the previous request is simply not counted.
        let usage = response.final_data.map(|fd| Usage {
            input_tokens: fd.prompt_eval_count as u32,
            output_tokens: fd.eval_count as u32,
            ..Usage::default()
        });

        Ok(LlmResponse { message, usage })
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<mpsc::UnboundedReceiver<StreamEvent>, PhazeError> {
        // If tools are provided, use non-streaming chat (Ollama streaming doesn't
        // reliably support tool calls) and convert to stream events
        if !tools.is_empty() {
            let response = self.chat(messages, tools).await?;
            let (tx, rx) = mpsc::unbounded();

            if let Some(reasoning) = &response.message.reasoning {
                let _ = tx.unbounded_send(StreamEvent::ReasoningDelta(reasoning.clone()));
            }
            if !response.message.content.is_empty() {
                let _ = tx.unbounded_send(StreamEvent::TextDelta(response.message.content.clone()));
            }

            if let Some(ref tool_calls) = response.message.tool_calls {
                for tc in tool_calls {
                    let _ = tx.unbounded_send(StreamEvent::ToolCallStart {
                        id: tc.id.clone(),
                        name: tc.function.name.clone(),
                    });
                    let _ = tx.unbounded_send(StreamEvent::ToolCallDelta {
                        id: tc.id.clone(),
                        arguments_delta: tc.function.arguments.clone(),
                    });
                    let _ = tx.unbounded_send(StreamEvent::ToolCallEnd { id: tc.id.clone() });
                }
            }

            let _ = tx.unbounded_send(StreamEvent::Done);
            return Ok(rx);
        }

        // No tools — use ollama-rs streaming API
        let request = self.request(messages, &[]);

        let stream = self
            .ollama
            .send_chat_messages_stream(request)
            .await
            .map_err(|e| PhazeError::Llm(format!("Ollama stream error: {e}")))?;

        let (tx, rx) = mpsc::unbounded();

        tokio::spawn(async move {
            let mut stream = stream;

            while let Some(result) =
                super::stream_cancel::next_unless_dropped(&mut stream, &tx).await
            {
                match result {
                    Ok(response) => {
                        if let Some(msg) = &response.message {
                            if let Some(thinking) = msg.thinking.as_ref().filter(|t| !t.is_empty())
                            {
                                let _ = tx
                                    .unbounded_send(StreamEvent::ReasoningDelta(thinking.clone()));
                            }
                            if !msg.content.is_empty() {
                                let _ =
                                    tx.unbounded_send(StreamEvent::TextDelta(msg.content.clone()));
                            }
                        }
                        if response.done {
                            let _ = tx.unbounded_send(StreamEvent::Done);
                            return;
                        }
                    }
                    Err(_) => {
                        let _ = tx.unbounded_send(StreamEvent::Error(
                            "Stream deserialization error".to_string(),
                        ));
                        break;
                    }
                }
            }

            let _ = tx.unbounded_send(StreamEvent::Done);
        });

        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve one response from a real local socket, writing each of `parts`
    /// as its own network chunk.
    async fn serve_once(parts: Vec<String>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            let _ = sock.read(&mut buf).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\nconnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).await.unwrap();
            for part in parts {
                sock.write_all(part.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            sock.shutdown().await.unwrap();
        });
        format!("http://{addr}")
    }

    fn line(message: serde_json::Value, done: bool) -> String {
        let mut v = serde_json::json!({
            "model": "qwen3.5:9b",
            "created_at": "2026-11-30T12:00:00Z",
            "message": message,
            "done": done,
        });
        if done {
            for (k, n) in [
                ("total_duration", 10),
                ("prompt_eval_count", 12),
                ("prompt_eval_duration", 1),
                ("eval_count", 7),
                ("eval_duration", 1),
            ] {
                v[k] = n.into();
            }
        }
        format!("{v}\n")
    }

    fn thinking(text: &str) -> String {
        line(
            serde_json::json!({"role": "assistant", "content": "", "thinking": text}),
            false,
        )
    }

    fn answer(text: &str, done: bool) -> String {
        line(
            serde_json::json!({"role": "assistant", "content": text}),
            done,
        )
    }

    async fn streamed(client: OllamaClient) -> (String, String) {
        let mut rx = client
            .chat_stream(&[Message::user("hi")], &[])
            .await
            .unwrap();
        let (mut reasoning, mut text) = (String::new(), String::new());
        while let Some(ev) = rx.next().await {
            match ev {
                StreamEvent::ReasoningDelta(r) => reasoning.push_str(&r),
                StreamEvent::TextDelta(t) => text.push_str(&t),
                StreamEvent::Error(e) => panic!("{e}"),
                StreamEvent::Done => break,
                _ => {}
            }
        }
        (reasoning, text)
    }

    #[tokio::test]
    async fn thinking_streams_as_reasoning_and_the_answer_as_text() {
        let parts = vec![
            thinking("Two plus "),
            thinking("two."),
            answer("Four", false),
            answer(".", true),
        ];
        let base = serve_once(parts).await;
        let client = OllamaClient::new("qwen3.5:9b")
            .with_base_url(base)
            .without_proxy();
        assert_eq!(
            streamed(client).await,
            ("Two plus two.".into(), "Four.".into())
        );
    }

    #[tokio::test]
    async fn lines_that_share_or_split_a_network_chunk_all_arrive() {
        // A fast model puts several lines in one chunk, and a long line can
        // be cut across two.
        let whole = [
            thinking("a"),
            thinking("b"),
            answer("Hello", false),
            answer(" there", true),
        ]
        .concat();
        let cut = whole.len() - 20;
        let parts = vec![whole[..cut].to_string(), whole[cut..].to_string()];
        let base = serve_once(parts).await;
        let client = OllamaClient::new("qwen3.5:9b")
            .with_base_url(base)
            .without_proxy();
        assert_eq!(streamed(client).await, ("ab".into(), "Hello there".into()));
    }

    #[tokio::test]
    async fn a_whole_reply_keeps_its_thinking_as_reasoning() {
        let body = line(
            serde_json::json!({"role": "assistant", "content": "Four.", "thinking": "Two plus two."}),
            true,
        );
        let base = serve_once(vec![body]).await;
        let client = OllamaClient::new("qwen3.5:9b")
            .with_base_url(base)
            .without_proxy();
        let reply = client.chat(&[Message::user("hi")], &[]).await.unwrap();
        assert_eq!(reply.message.content, "Four.");
        assert_eq!(reply.message.reasoning.as_deref(), Some("Two plus two."));
        let usage = reply.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (12, 7));
    }

    #[test]
    fn think_is_sent_only_when_set() {
        let body = |client: &OllamaClient| {
            serde_json::to_value(client.request(&[Message::user("hi")], &[])).unwrap()
        };
        let default = OllamaClient::new("qwen3.5:9b");
        assert!(
            body(&default).get("think").is_none(),
            "unset leaves the model's own default"
        );
        assert_eq!(body(&default.with_think(false))["think"], false);
    }

    #[test]
    fn thinking_goes_back_only_in_the_tool_loop_under_way() {
        let call = ToolCall {
            id: "c1".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: "{\"path\":\"a.rs\"}".into(),
            },
        };
        let messages = vec![
            Message::system("sys"),
            Message::user("first"),
            Message::assistant("old answer").with_reasoning("old thinking"),
            Message::user("second"),
            Message::assistant_with_tools("", vec![call]).with_reasoning("plan the read"),
            Message::tool_result("c1", "fn main() {}"),
        ];
        let sent = OllamaClient::to_ollama_messages(&messages);
        let thinking: Vec<Option<&str>> = sent.iter().map(|m| m.thinking.as_deref()).collect();
        assert_eq!(
            thinking,
            vec![None, None, None, None, Some("plan the read"), None]
        );
        let json = serde_json::to_value(&sent[2]).unwrap();
        assert!(
            json.get("thinking").is_none(),
            "no empty thinking field on the wire"
        );
    }
}
