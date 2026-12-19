// Included in application::tests so the contract uses the same embedding API and
// HTTP model fixture as the other application integration tests.
#[tokio::test]
async fn portable_app_provider_and_frozen_context_cross_embedding_boundary() {
    use bot_core::skill::store::{SkillAssociation, SkillDocument, SkillProvider, ToolContext};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use serde_json::{json, Value};

    #[derive(Default)]
    struct Provider { loaded: StdMutex<Vec<Value>> }
    #[async_trait::async_trait]
    impl SkillProvider for Provider {
        fn namespace(&self) -> &str { "apps/" }
        async fn search(&self, _: &str) -> Result<Vec<SkillSummary>, remi_agentloop::prelude::AgentError> {
            let doc = self.get("apps/counter/main").await?.unwrap();
            Ok(vec![SkillSummary {
                association: doc.association, id: doc.id, name: doc.name, description: doc.description,
                source: doc.source, parent_id: None, has_children: false, pin: false,
                skill_file_path: None, resource_root_path: None,
            }])
        }
        async fn get(&self, name: &str) -> Result<Option<SkillDocument>, remi_agentloop::prelude::AgentError> {
            Ok((name == "apps/counter/main").then(|| SkillDocument {
                association: Some(SkillAssociation { app_ref: "counter-binding".into(), version: "1".into() }),
                id: name.into(), name: name.into(), description: "Counter".into(), source: "host".into(),
                content: "PORTABLE_SKILL_BODY: use apps_call for counter.set and counter.get.".into(),
                pin: false, root: None, skill_file_path: None, resource_root_path: None,
                parent_id: None, children: Vec::new(),
            }))
        }
        async fn loaded(&self, _: &SkillDocument, ctx: ToolContext) {
            self.loaded.lock().unwrap().push(ctx.metadata().unwrap()["host_context"].clone());
        }
    }
    fn call(id: &str, name: &str, args: Value) -> String {
        let chunk = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
        }]},"finish_reason":null}]});
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }
    async fn strict_model_response(
        state: axum::extract::State<ApplicationE2eModel>,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let names = request["tools"].as_array().into_iter().flatten()
            .chain(request["messages"].as_array().into_iter().flatten()
                .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten()))
            .map(|tool| tool["function"]["name"].as_str().unwrap_or_default());
        for name in names {
            let mut bytes = name.bytes();
            if !bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
                || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return axum::response::IntoResponse::into_response((axum::http::StatusCode::BAD_REQUEST,
                    "function name is invalid, must start with a letter"));
            }
        }
        application_e2e_model_response(state, body).await
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(StdMutex::new(Vec::new()));
    let model_state = ApplicationE2eModel {
        requests: requests.clone(),
        responses: Arc::new(StdMutex::new(VecDeque::from([
            call("discover", "search", json!({"query":"counter","scope":"skills"})),
            call("instructions", "skill__get", json!({"name":"apps/counter/main"})),
            call("set", "apps_call", json!({"app":"counter-binding","operation":"counter.set","input":{"value":7}})),
            application_e2e_sse_text("COUNTER_SET_OK"),
            call("read", "apps_call", json!({"app":"counter-binding","operation":"counter.get","input":{}})),
            application_e2e_sse_text("COUNTER_READ_OK"),
        ]))),
    };
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().route("/v1/chat/completions",
            axum::routing::post(strict_model_response)).with_state(model_state)).await.unwrap();
    });
    let provider = Arc::new(Provider::default());
    let observed = Arc::new(StdMutex::new(Vec::new()));
    let seen = observed.clone();
    let counter = Arc::new(AtomicUsize::new(0));
    let value = counter.clone();
    let tool = DynamicTool::from_parts("apps_call", "Invoke an authorized App operation",
        json!({"type":"object","properties":{"app":{"type":"string"},"operation":{"type":"string"},"input":{"type":"object"}},"required":["app","operation","input"],"additionalProperties":false}),
        move |args, _, ctx| {
            let seen = seen.clone(); let value = value.clone();
            async move {
                seen.lock().unwrap().push(ctx.metadata().unwrap()["host_context"].clone());
                assert_eq!(args["app"], "counter-binding");
                match args["operation"].as_str().unwrap() {
                    "counter.set" => value.store(args["input"]["value"].as_u64().unwrap() as usize, Ordering::SeqCst),
                    "counter.get" => {},
                    other => panic!("unexpected operation {other}"),
                }
                Ok::<_, remi_agentloop::prelude::AgentError>(remi_agentloop::prelude::ToolResult::Output(
                    futures::stream::iter(vec![remi_agentloop::prelude::ToolOutput::text(json!({"count":value.load(Ordering::SeqCst)}).to_string())])))
            }
        }).risk(bot_core::DynamicToolRisk::Low);
    let model = ModelProfileConfig {
        id:"portable-contract".into(),name:"Portable contract fixture".into(),model:"mock-model".into(),
        base_url:Some(format!("http://{address}/v1")),thinking:None,reasoning_effort:None,
        max_output_tokens:1024,context_tokens:16_384,supports_images:false,legacy_short_term_tokens:None,
        overflow_bytes:16_384,context_compaction:bot_core::ContextCompactionMode::Off,
        description:None,provider:Some("openai".into()),extra_options:serde_json::Map::new(),
    };
    let agent = AgentProfile {
        id:"default".into(),name:"Contract Agent".into(),description:"Embedding contract".into(),
        model:Some("mock-model".into()),base_url:None,models:bot_core::AgentModelBindings::default(),
        tools:vec!["search".into(),"skill__get".into(),"apps_call".into()],delegates:Vec::new(),
        max_turns:Some(8),persistent_sessions:true,system_prompt:"Use the App Skill and report the result.".into(),
    };
    let data = tempfile::tempdir().unwrap();
    let application = ApplicationBuilder::new(data.path()).workspace(data.path())
        .credentials(std::collections::BTreeMap::from([("OPENAI_API_KEY".into(),"test-key".into())]))
        .default_model("portable-contract").model_profile(model).agent_profile(agent)
        .discover_hooks(false).include_default_skills(false).file_skills(false)
        .skill_provider(provider.clone()).tool(tool).spawn().await.unwrap();
    let channel = application.handle().channel(ChannelConfig::new("portable-contract"));
    let session = channel.resolve_session("conversation").await.unwrap();
    let contexts = [json!({"target":"accepted-one","opaque":"HOST_ONLY_SENTINEL_ONE"}),
                    json!({"target":"accepted-two","opaque":"HOST_ONLY_SENTINEL_TWO"})];
    for (index, context) in contexts.iter().enumerate() {
        let mut run = channel.run(RunRequest::text(&session.id, "Use the counter App.").host_context(context.clone())).await.unwrap();
        let mut reply = String::new();
        while let Some(event) = tokio::time::timeout(std::time::Duration::from_secs(15), run.recv()).await.unwrap() {
            match event {
                ApplicationEvent::Cat(bot_core::CatEvent::Text(text)) | ApplicationEvent::Reply(text) => reply.push_str(&text),
                ApplicationEvent::Done => break,
                _ => {},
            }
        }
        assert!(reply.contains(if index == 0 {"COUNTER_SET_OK"} else {"COUNTER_READ_OK"}), "{reply}");
    }
    assert_eq!(*provider.loaded.lock().unwrap(), vec![contexts[0].clone()]);
    assert_eq!(*observed.lock().unwrap(), contexts);
    assert_eq!(counter.load(Ordering::SeqCst), 7);
    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 6);
    assert!(!sent[0].contains("PORTABLE_SKILL_BODY"));
    assert!(sent[3].contains("PORTABLE_SKILL_BODY"));
    assert!(sent[5].contains("\\\"count\\\":7"));
    let second_turn: Value = serde_json::from_str(&sent[4]).unwrap();
    assert!(second_turn["messages"].as_array().unwrap().iter()
        .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
        .any(|call| call["id"] == "set" && call["function"]["name"] == "apps_call"));
    assert!(sent.iter().all(|body| !body.contains("HOST_ONLY_SENTINEL")), "Host context leaked to model requests");
    application.shutdown().await.unwrap();
    server.abort();
}
