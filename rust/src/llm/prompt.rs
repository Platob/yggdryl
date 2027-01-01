//! Prompt template formatting per `ModelFamily`.

use crate::llm::{ChatMessage, Role};
use crate::model::ModelFamily;

/// Formats multi-turn `ChatMessage`s into an architecture-appropriate prompt string.
pub fn format_prompt(family: &ModelFamily, messages: &[ChatMessage]) -> String {
    match family {
        ModelFamily::SmolLm | ModelFamily::Qwen2 => {
            let mut prompt = String::new();
            for msg in messages {
                let role = match msg.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "user",
                };
                prompt.push_str("<|im_start|>");
                prompt.push_str(role);
                prompt.push('\n');
                if msg.role == Role::Tool {
                    if let Some(name) = &msg.name {
                        prompt.push_str(&format!("[Tool Result: {name}]\n"));
                    }
                }
                prompt.push_str(&msg.content);
                prompt.push_str("<|im_end|>\n");
            }
            prompt.push_str("<|im_start|>assistant\n");
            prompt
        }
        ModelFamily::Llama => {
            let mut prompt = String::from("<|begin_of_text|>");
            for msg in messages {
                let role = match msg.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "ipython",
                };
                prompt.push_str(&format!(
                    "<|start_header_id|>{role}<|end_header_id|>\n\n{}<|eot_id|>",
                    msg.content
                ));
            }
            prompt.push_str("<|start_header_id|>assistant<|end_header_id|>\n\n");
            prompt
        }
        _ => {
            let mut prompt = String::new();
            for msg in messages {
                prompt.push_str(&format!("{}: {}\n", msg.role, msg.content));
            }
            prompt.push_str("assistant: ");
            prompt
        }
    }
}
