use serde::{Deserialize, Serialize};

use crate::generation::{
    options::GenerationOptions,
    parameters::{FormatType, KeepAlive},
};

use super::ChatMessage;

/// A chat message request to Ollama.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessageRequest {
    #[serde(rename = "model")]
    pub model_name: String,
    pub messages: Vec<ChatMessage>,
    pub options: Option<GenerationOptions>,
    pub template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<FormatType>,
    /// Tool definitions for function calling (Ollama API)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<serde_json::Value>>,
    /// How long the model stays loaded after this request (Ollama's
    /// default: 5 minutes).
    #[serde(skip_serializing_if = "Option::is_none", skip_deserializing)]
    pub keep_alive: Option<KeepAlive>,
    /// Whether a thinking model thinks before it answers. Unset: the
    /// model's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub think: Option<bool>,
    pub(crate) stream: bool,
}

impl ChatMessageRequest {
    pub fn new(model_name: String, messages: Vec<ChatMessage>) -> Self {
        Self {
            model_name,
            messages,
            options: None,
            template: None,
            format: None,
            tools: None,
            keep_alive: None,
            think: None,
            // Stream value will be overwritten by Ollama::send_chat_messages_stream() and Ollama::send_chat_messages() methods
            stream: false,
        }
    }

    /// Additional model parameters listed in the documentation for the Modelfile
    pub fn options(mut self, options: GenerationOptions) -> Self {
        self.options = Some(options);
        self
    }

    /// The full prompt or prompt template (overrides what is defined in the Modelfile)
    pub fn template(mut self, template: String) -> Self {
        self.template = Some(template);
        self
    }

    // The format to return a response in. Currently the only accepted value is `json`
    pub fn format(mut self, format: FormatType) -> Self {
        self.format = Some(format);
        self
    }

    /// How long the model stays loaded after this request.
    pub fn keep_alive(mut self, keep_alive: KeepAlive) -> Self {
        self.keep_alive = Some(keep_alive);
        self
    }

    /// Turn a thinking model's thinking on or off for this request.
    pub fn think(mut self, think: bool) -> Self {
        self.think = Some(think);
        self
    }

    /// Set tool definitions for function calling
    pub fn tools(mut self, tools: Vec<serde_json::Value>) -> Self {
        self.tools = Some(tools);
        self
    }
}
