//! Prompt template formatting per `ModelFamily`.

use crate::llm::{ChatMessage, Role};
use crate::model::ModelFamily;

/// Formats multi-turn `ChatMessage`s into an architecture-appropriate prompt string.
pub fn format_prompt(family: &ModelFamily, messages: &[ChatMessage]) -> String {
    match family {
        ModelFamily::SmolLm
        | ModelFamily::Qwen2
        | ModelFamily::Qwen3
        | ModelFamily::Qwen3Moe
        | ModelFamily::Glm
        | ModelFamily::Nemotron => {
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
                if msg.role == Role::Tool {
                    if let Some(name) = &msg.name {
                        prompt.push_str(&format!(
                            "<|start_header_id|>{role}<|end_header_id|>\n\n[Tool Result: {name}]\n{}<|eot_id|>",
                            msg.content
                        ));
                        continue;
                    }
                }
                prompt.push_str(&format!(
                    "<|start_header_id|>{role}<|end_header_id|>\n\n{}<|eot_id|>",
                    msg.content
                ));
            }
            prompt.push_str("<|start_header_id|>assistant<|end_header_id|>\n\n");
            prompt
        }
        ModelFamily::Mistral | ModelFamily::Mixtral => {
            let mut prompt = String::from("<s>");
            let mut pending_system = String::new();
            let mut emitted_inst = false;
            for msg in messages {
                match msg.role {
                    Role::System => {
                        if !pending_system.is_empty() {
                            pending_system.push_str("\n\n");
                        }
                        pending_system.push_str(msg.content.trim());
                    }
                    Role::User => {
                        prompt.push_str("[INST] ");
                        if !pending_system.is_empty() {
                            prompt.push_str(&pending_system);
                            prompt.push_str("\n\n");
                            pending_system.clear();
                        }
                        prompt.push_str(&msg.content);
                        prompt.push_str(" [/INST]");
                        emitted_inst = true;
                    }
                    Role::Tool => {
                        prompt.push_str("[INST] ");
                        if !pending_system.is_empty() {
                            prompt.push_str(&pending_system);
                            prompt.push_str("\n\n");
                            pending_system.clear();
                        }
                        if let Some(name) = &msg.name {
                            prompt.push_str(&format!("[Tool Result: {name}]\n"));
                        } else {
                            prompt.push_str("[Tool Result]\n");
                        }
                        prompt.push_str(&msg.content);
                        prompt.push_str(" [/INST]");
                        emitted_inst = true;
                    }
                    Role::Assistant => {
                        prompt.push(' ');
                        prompt.push_str(&msg.content);
                        prompt.push_str("</s>");
                    }
                }
            }
            if !emitted_inst && !pending_system.is_empty() {
                prompt.push_str("[INST] ");
                prompt.push_str(&pending_system);
                prompt.push_str(" [/INST]");
            }
            prompt
        }
        ModelFamily::Gemma => {
            let mut prompt = String::new();
            let mut pending_system = String::new();
            let mut emitted_user = false;
            for msg in messages {
                match msg.role {
                    Role::System => {
                        if !pending_system.is_empty() {
                            pending_system.push_str("\n\n");
                        }
                        pending_system.push_str(msg.content.trim());
                    }
                    Role::User => {
                        prompt.push_str("<start_of_turn>user\n");
                        if !pending_system.is_empty() {
                            prompt.push_str(&pending_system);
                            prompt.push_str("\n\n");
                            pending_system.clear();
                        }
                        prompt.push_str(&msg.content);
                        prompt.push_str("<end_of_turn>\n");
                        emitted_user = true;
                    }
                    Role::Tool => {
                        prompt.push_str("<start_of_turn>user\n");
                        if !pending_system.is_empty() {
                            prompt.push_str(&pending_system);
                            prompt.push_str("\n\n");
                            pending_system.clear();
                        }
                        if let Some(name) = &msg.name {
                            prompt.push_str(&format!("[Tool Result: {name}]\n"));
                        } else {
                            prompt.push_str("[Tool Result]\n");
                        }
                        prompt.push_str(&msg.content);
                        prompt.push_str("<end_of_turn>\n");
                        emitted_user = true;
                    }
                    Role::Assistant => {
                        prompt.push_str("<start_of_turn>model\n");
                        prompt.push_str(&msg.content);
                        prompt.push_str("<end_of_turn>\n");
                    }
                }
            }
            if !emitted_user && !pending_system.is_empty() {
                prompt.push_str("<start_of_turn>user\n");
                prompt.push_str(&pending_system);
                prompt.push_str("<end_of_turn>\n");
            }
            prompt.push_str("<start_of_turn>model\n");
            prompt
        }
        ModelFamily::DeepSeek => {
            let mut prompt = String::from("<｜begin▁of▁sentence｜>");
            for msg in messages {
                match msg.role {
                    Role::System => {
                        prompt.push_str(msg.content.trim());
                    }
                    Role::User => {
                        prompt.push_str("<｜User｜>");
                        prompt.push_str(&msg.content);
                    }
                    Role::Tool => {
                        prompt.push_str("<｜User｜>");
                        if let Some(name) = &msg.name {
                            prompt.push_str(&format!("[Tool Result: {name}]\n"));
                        }
                        prompt.push_str(&msg.content);
                    }
                    Role::Assistant => {
                        prompt.push_str("<｜Assistant｜>");
                        prompt.push_str(&msg.content);
                        prompt.push_str("<｜end▁of▁sentence｜>");
                    }
                }
            }
            prompt.push_str("<｜Assistant｜>");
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
