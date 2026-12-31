//! End-to-end: a scripted model drives the real tool loop through the local
//! directory tools, then answers with the company it profiled.

use async_trait::async_trait;
use rawmate_agent_protocol::AgentManifest;
use rawmate_directory::{Company, DirectoryIndex, Snapshot};
use rawmate_memory::Memory;
use rawmate_models::{
    Capabilities, ChatMessage, ChatResult, ModelError, ModelProvider, ModelResult, ToolCall,
    ToolSpec, Usage,
};
use rawmate_runtime::{AgentRuntime, DenyAllApprovals, MemoryEventSink};
use rawmate_tools::default_tools;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

struct Scripted {
    responses: Mutex<VecDeque<ChatResult>>,
}

impl Scripted {
    fn new(responses: Vec<ChatResult>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

fn scripted_result(content: &str, tool_calls: Vec<ToolCall>) -> ChatResult {
    ChatResult {
        content: content.into(),
        tool_calls,
        usage: Usage {
            prompt_tokens: 11,
            completion_tokens: 7,
        },
        model: "scripted-1".into(),
        provider: "fake".into(),
    }
}

#[async_trait]
impl ModelProvider for Scripted {
    fn name(&self) -> &str {
        "fake"
    }
    fn model(&self) -> &str {
        "scripted-1"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_calling: true,
            ..Default::default()
        }
    }
    async fn chat(
        &self,
        _messages: &[ChatMessage],
        _tools: &[ToolSpec],
    ) -> ModelResult<ChatResult> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ModelError::Provider {
                provider: "fake".into(),
                message: "script exhausted".into(),
            })
    }
}

fn test_index() -> DirectoryIndex {
    DirectoryIndex::from_snapshot(Snapshot {
        version: 1,
        generated_at: Some("2026-12-16T00:00:00Z".into()),
        companies: vec![
            Company {
                id: "c1".into(),
                slug: "anil-soap".into(),
                company_name: "Anil Soap Industries".into(),
                country: Some("IN".into()),
                state_code: Some("MH".into()),
                categories: vec!["hotel soap toiletries".into()],
                products: vec!["Bath Soap".into()],
                website: Some("https://www.anilsoapindustries.co.in".into()),
                ..Default::default()
            },
            Company {
                id: "c2".into(),
                slug: "berenz-packaging".into(),
                company_name: "Berenz Packaging Corporation".into(),
                country: Some("US".into()),
                state_code: Some("WI".into()),
                categories: vec!["corrugated packaging boxes".into()],
                products: vec!["Boxes".into()],
                website: Some("https://berenzpackaging.com".into()),
                ..Default::default()
            },
        ],
    })
}

fn manifest(tools: &[&str]) -> AgentManifest {
    let tools_json = tools
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(",");
    AgentManifest::parse(&format!(
        r#"{{
            "schema_version": "0.1.0",
            "id": "test/buyer-directory",
            "name": "Buyer Directory Test",
            "version": "0.1.0",
            "side": "buyer",
            "system_prompt": "You are a test agent.",
            "model": {{ "provider": "fake" }},
            "tools": [{tools_json}]
        }}"#
    ))
    .unwrap()
}

#[tokio::test]
async fn buyer_agent_uses_directory_search_then_profile() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let model = Arc::new(Scripted::new(vec![
        scripted_result(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "directory_search".into(),
                arguments: r#"{"query":"soap","country":"IN","limit":5}"#.into(),
            }],
        ),
        scripted_result(
            "",
            vec![ToolCall {
                id: "c2".into(),
                name: "company_profile".into(),
                arguments: r#"{"key":"anil-soap"}"#.into(),
            }],
        ),
        scripted_result(
            "Anil Soap Industries matches: hotel soap toiletries in Maharashtra, India.",
            vec![],
        ),
    ]));

    let events: Arc<dyn rawmate_agent_sdk::EventSink> =
        Arc::new(MemoryEventSink::new(memory.clone()));
    let runtime = AgentRuntime::new(
        memory.clone(),
        rawmate_config::Config::default(),
        default_tools(
            None,
            Some(Arc::new(test_index())),
            vec![],
            None,
            None,
            memory.clone(),
            None,
        ),
        events,
        Arc::new(DenyAllApprovals),
    );
    runtime
        .models
        .lock()
        .await
        .insert("fake".into(), model.clone());

    let out = runtime
        .run_prompt(
            manifest(&["directory_search", "company_profile"]),
            "sys".into(),
            json!({"message": "find soap suppliers in India"}),
            vec![],
        )
        .await
        .unwrap();

    assert_eq!(
        out["answer"],
        "Anil Soap Industries matches: hotel soap toiletries in Maharashtra, India."
    );
    let steps = out["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["tool"], "directory_search");
    assert_eq!(steps[0]["ok"], true);
    assert_eq!(steps[1]["tool"], "company_profile");
    assert_eq!(steps[1]["ok"], true);

    let run = memory
        .get_run(out["run_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(run.status, "completed");
}
