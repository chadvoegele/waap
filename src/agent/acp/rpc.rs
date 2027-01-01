use std::io;
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::Receiver;

use super::super::commands::{Command, CommandError, CommandRequest};
use super::{stage, AgentRunOptions, RunOutcome};

pub(super) struct ServerCapabilities {
    session_resume: bool,
}

impl ServerCapabilities {
    pub(super) fn require_resume(self) -> io::Result<()> {
        if !self.session_resume {
            return Err(io::Error::new(io::ErrorKind::Unsupported,
                "server does not advertise sessionCapabilities.resume; create a new agent with a server that supports resume"));
        }
        Ok(())
    }
}

pub(super) struct Client<R, W, O> {
    reader: R,
    writer: W,
    output: O,
    next_id: u64,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin, O: AsyncWrite + Unpin> Client<R, W, O> {
    pub(super) fn new(reader: R, writer: W, output: O) -> Self {
        Self {
            reader,
            writer,
            output,
            next_id: 1,
        }
    }

    pub(super) async fn initialize(&mut self) -> io::Result<ServerCapabilities> {
        const PROTOCOL_VERSION: u64 = 1;
        let result = self
            .request(
                "initialize",
                json!({"protocolVersion":PROTOCOL_VERSION, "clientCapabilities":{}}),
            )
            .await?;
        if result["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION) {
            return Err(invalid(format!(
                "expected protocolVersion {PROTOCOL_VERSION} from server"
            )));
        }
        Ok(ServerCapabilities {
            session_resume: parse_session_resume(&result)?,
        })
    }

    pub(super) async fn new_session(
        &mut self,
        cwd: &Path,
        options: &AgentRunOptions,
    ) -> io::Result<String> {
        let cwd = encode_cwd_as_utf8(cwd)?;
        let result = self
            .request("session/new", json!({"cwd":cwd, "mcpServers":[]}))
            .await?;
        let session_id = result["sessionId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid("expected a nonempty sessionId"))?
            .to_owned();
        self.apply_config_options(&session_id, result, options)
            .await?;
        Ok(session_id)
    }

    pub(super) async fn resume_session(
        &mut self,
        session: &str,
        cwd: &Path,
        options: &AgentRunOptions,
    ) -> io::Result<()> {
        let cwd = encode_cwd_as_utf8(cwd)?;
        let result = self
            .request(
                "session/resume",
                json!({"sessionId":session, "cwd":cwd, "mcpServers":[]}),
            )
            .await?;
        let object = result
            .as_object()
            .ok_or_else(|| invalid("expected a JSON object from session/resume"))?;
        if object
            .get("sessionId")
            .is_some_and(|returned| returned.as_str() != Some(session))
        {
            return Err(invalid(
                "server returned a different sessionId from session/resume",
            ));
        }
        self.apply_config_options(session, result, options).await
    }

    async fn apply_config_options(
        &mut self,
        session: &str,
        response: Value,
        options: &AgentRunOptions,
    ) -> io::Result<()> {
        let requested = [
            options.model.as_deref().map(|value| ("model", value)),
            options
                .reasoning_effort
                .map(|effort| ("thought_level", effort.as_str())),
        ];
        if requested.iter().all(Option::is_none) {
            return Ok(());
        }
        self.set_and_verify_config_options(session, response, requested)
            .await
            .map_err(|error| {
                io::Error::new(error.kind(), format!("session/set_config_option: {error}"))
            })
    }

    async fn set_and_verify_config_options(
        &mut self,
        session: &str,
        mut response: Value,
        requested: [Option<(&str, &str)>; 2],
    ) -> io::Result<()> {
        for (category, value) in requested.into_iter().flatten() {
            let id = find_select_option(&response["configOptions"], category)?
                .0
                .to_owned();
            response = self
                .request(
                    "session/set_config_option",
                    json!({"sessionId":session, "configId":id, "value":value}),
                )
                .await?;
            if !response.is_object() || !response["configOptions"].is_array() {
                return Err(invalid(
                    "expected configOptions array from session/set_config_option",
                ));
            }
        }
        for (category, value) in requested.into_iter().flatten() {
            let (_, current) = find_select_option(&response["configOptions"], category)?;
            if current != value {
                return Err(invalid(format!(
                    "server did not apply {category} value {value:?}"
                )));
            }
        }
        Ok(())
    }

    pub(super) async fn prompt(
        &mut self,
        session: &str,
        text: &str,
        mut commands: Receiver<Command>,
    ) -> io::Result<RunOutcome> {
        let id = self
            .send_request(
                "session/prompt",
                json!({"sessionId":session, "prompt":[{"type":"text", "text":text}]}),
            )
            .await?;
        let mut bytes = Vec::new();
        loop {
            tokio::select! {
                biased;
                frame = self.read_frame(&mut bytes) => {
                    if let Some(result) = self.handle_frame(frame?, id, Some(session)).await? {
                        return decode_prompt_result(result);
                    }
                }
                Some(command) = commands.recv() => match command {
                    Command::Steer { mut request, .. } => reject_steer(&mut request),
                    Command::Stop(mut request) if Instant::now() >= request.deadline => {
                        request.respond(Err(reject_stop("timeout", "ACP stop expired before dispatch")));
                    }
                    Command::Stop(request) => {
                        return self.cancel_prompt(id, session, &mut bytes, commands, request).await;
                    }
                }
            }
        }
    }

    async fn cancel_prompt(
        &mut self,
        id: u64,
        session: &str,
        bytes: &mut Vec<u8>,
        mut commands: Receiver<Command>,
        mut request: CommandRequest,
    ) -> io::Result<RunOutcome> {
        let settle = tokio::time::timeout_at(request.deadline.into(), async {
            self.send(
                json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":session}}),
            )
            .await
            .map_err(|error| stage("session/cancel", error))?;
            decode_prompt_result(self.read_response(bytes, id, Some(session)).await?)
        });
        tokio::pin!(settle);
        let outcome = loop {
            tokio::select! {
                result = &mut settle => break result.unwrap_or_else(|_| {
                    Err(io::Error::new(io::ErrorKind::TimedOut,
                        "timed out sending session/cancel or waiting for the prompt response"))
                }),
                Some(command) = commands.recv() => match command {
                    Command::Steer { mut request, .. } => reject_steer(&mut request),
                    Command::Stop(mut request) => {
                        request.respond(Err(reject_stop("busy", "ACP cancellation is already pending")));
                    }
                },
            }
        };
        request.respond(match &outcome {
            Ok(RunOutcome::Aborted) => Ok(()),
            Ok(_) => Err(reject_stop(
                "turn_finished",
                "ACP prompt finished without cancellation",
            )),
            Err(_) => Err(CommandError::acceptance_unknown(
                "ACP did not confirm cancellation; inspect agent status with waap agent get",
            )),
        });
        outcome
    }

    async fn request(&mut self, method: &str, params: Value) -> io::Result<Value> {
        let id = self.send_request(method, params).await?;
        self.read_response(&mut Vec::new(), id, None).await
    }

    async fn send_request(&mut self, method: &str, params: Value) -> io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await?;
        Ok(id)
    }

    async fn read_response(
        &mut self,
        bytes: &mut Vec<u8>,
        id: u64,
        session: Option<&str>,
    ) -> io::Result<Value> {
        loop {
            let frame = self.read_frame(bytes).await?;
            if let Some(result) = self.handle_frame(frame, id, session).await? {
                return Ok(result);
            }
        }
    }

    async fn handle_frame(
        &mut self,
        frame: Value,
        id: u64,
        session: Option<&str>,
    ) -> io::Result<Option<Value>> {
        let Some(method) = frame.get("method") else {
            return decode_response(frame, id).map(Some);
        };
        self.handle_method(method, &frame, session).await?;
        Ok(None)
    }

    async fn read_frame(&mut self, bytes: &mut Vec<u8>) -> io::Result<Value> {
        // read_until retains partial bytes if a control command wins the select.
        self.reader.read_until(b'\n', bytes).await?;
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server stdout closed before response",
            ));
        }
        if !bytes.ends_with(b"\n") {
            return Err(invalid("unterminated JSON-RPC frame"));
        }
        let frame: Value = serde_json::from_slice(bytes).map_err(|error| {
            invalid(format!(
                "invalid JSON-RPC frame at column {}",
                error.column()
            ))
        })?;
        bytes.clear();
        if frame["jsonrpc"] != "2.0" {
            return Err(invalid("expected a JSON-RPC 2.0 message"));
        }
        Ok(frame)
    }

    async fn handle_method(
        &mut self,
        method: &Value,
        frame: &Value,
        session: Option<&str>,
    ) -> io::Result<()> {
        let method = method
            .as_str()
            .ok_or_else(|| invalid("expected a JSON-RPC method name"))?;
        if frame.get("result").is_some()
            || frame.get("error").is_some()
            || frame
                .get("params")
                .is_some_and(|params| !params.is_object() && !params.is_array())
        {
            return Err(invalid("invalid JSON-RPC method envelope"));
        }
        if let Some(id) = frame.get("id") {
            return self.send(reply_to_server_request(method, id)?).await;
        }
        if method != "session/update" {
            return Ok(());
        }
        if let Some(text) = assistant_text(&frame["params"], session)? {
            self.output.write_all(text.as_bytes()).await?;
            self.output.flush().await?;
        }
        Ok(())
    }

    async fn send(&mut self, message: Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await
    }
}

fn decode_prompt_result(result: Value) -> io::Result<RunOutcome> {
    match result["stopReason"].as_str() {
        Some("cancelled") => Ok(RunOutcome::Aborted),
        Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal") => {
            Ok(RunOutcome::Completed)
        }
        _ => Err(invalid("expected an ACP v1 stopReason")),
    }
}

fn reject_stop(code: &'static str, message: &str) -> CommandError {
    CommandError::Rejected {
        code,
        message: message.into(),
    }
}

fn reject_steer(request: &mut CommandRequest) {
    request.respond(Err(CommandError::not_implemented("acp", "steer")));
}

fn encode_cwd_as_utf8(cwd: &Path) -> io::Result<&str> {
    cwd.to_str()
        .ok_or_else(|| invalid("checkout path is not UTF-8"))
}

fn parse_session_resume(result: &Value) -> io::Result<bool> {
    let mut capabilities = result;
    for key in ["agentCapabilities", "sessionCapabilities"] {
        match &capabilities[key] {
            Value::Null => return Ok(false),
            object @ Value::Object(_) => capabilities = object,
            _ => return Err(invalid(format!("expected {key} to be an object"))),
        }
    }
    match capabilities.get("resume") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Object(_)) | Some(Value::Bool(true)) => Ok(true),
        Some(_) => Err(invalid(
            "expected sessionCapabilities.resume to be an object",
        )),
    }
}

fn reply_to_server_request(method: &str, id: &Value) -> io::Result<Value> {
    if !id.is_number() && !id.is_string() {
        return Err(invalid("invalid server request ID"));
    }
    if method == "session/request_permission" {
        return Ok(json!({"jsonrpc":"2.0", "id":id, "result":{"outcome":{"outcome":"cancelled"}}}));
    }
    Ok(json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}}))
}

fn decode_response(mut frame: Value, id: u64) -> io::Result<Value> {
    if frame["id"].as_u64() != Some(id) {
        return Err(invalid(format!("expected JSON-RPC response ID {id}")));
    }
    match (frame.get("result"), frame.get("error")) {
        (Some(_), None) => Ok(frame["result"].take()),
        (None, Some(error)) if error["message"].is_string() => {
            let code = error["code"]
                .as_i64()
                .ok_or_else(|| invalid("invalid JSON-RPC error code"))?;
            Err(io::Error::other(format!(
                "server returned JSON-RPC error {code}"
            )))
        }
        _ => Err(invalid("expected a JSON-RPC result or error")),
    }
}

fn assistant_text<'a>(params: &'a Value, session: Option<&str>) -> io::Result<Option<&'a str>> {
    let session_id = params["sessionId"]
        .as_str()
        .ok_or_else(|| invalid("session/update is missing sessionId"))?;
    let update = &params["update"];
    let kind = update["sessionUpdate"]
        .as_str()
        .ok_or_else(|| invalid("session/update is missing sessionUpdate"))?;
    if Some(session_id) != session || kind != "agent_message_chunk" {
        return Ok(None);
    }
    let content = &update["content"];
    match content["type"].as_str() {
        Some("text") => content["text"]
            .as_str()
            .map(Some)
            .ok_or_else(|| invalid("assistant text chunk is missing text")),
        Some(_) => Ok(None),
        None => Err(invalid("assistant chunk is missing content type")),
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn find_select_option<'a>(
    config_options: &'a Value,
    category: &str,
) -> io::Result<(&'a str, &'a str)> {
    if config_options.is_null() {
        return Err(unsupported_config_category(category));
    }
    let entries = config_options
        .as_array()
        .ok_or_else(|| invalid("expected configOptions to be an array"))?;
    let mut found = None;
    for entry in entries {
        if entry["category"].as_str() != Some(category) || entry["type"].as_str() != Some("select")
        {
            continue;
        }
        if found.is_some() {
            return Err(invalid(format!(
                "server advertised multiple {category} configOptions"
            )));
        }
        let id = entry["id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid("expected a nonempty configOptions id"))?;
        let current = entry["currentValue"]
            .as_str()
            .ok_or_else(|| invalid("expected configOptions currentValue to be a string"))?;
        found = Some((id, current));
    }
    found.ok_or_else(|| unsupported_config_category(category))
}

fn unsupported_config_category(category: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("server does not advertise a selectable {category} config option"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{self as tokio_io, BufReader};
    use tokio::sync::mpsc;

    fn no_commands() -> Receiver<Command> {
        mpsc::channel(1).1
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_cancel_times_out_without_reporting_success() {
        let (_server, reader) = tokio_io::duplex(1024);
        let mut client = Client::new(BufReader::new(reader), Vec::new(), tokio_io::sink());
        let (tx, commands) = mpsc::channel(1);
        let (request, reply) = CommandRequest::new(Instant::now() + Duration::from_secs(1));
        tx.send(Command::Stop(request)).await.unwrap();
        let error = client.prompt("s", "text", commands).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(matches!(
            reply.await.unwrap(),
            Err(CommandError::AcceptanceUnknown { .. })
        ));
        assert!(String::from_utf8(client.writer)
            .unwrap()
            .contains("session/cancel"));
    }

    #[tokio::test]
    async fn expired_stop_is_not_sent_to_the_server() {
        let (mut server, reader) = tokio_io::duplex(1024);
        let mut client = Client::new(BufReader::new(reader), Vec::new(), tokio_io::sink());
        let (tx, commands) = mpsc::channel(1);
        let (request, reply) = CommandRequest::new(Instant::now());
        tx.send(Command::Stop(request)).await.unwrap();
        let complete = async {
            assert!(matches!(
                reply.await.unwrap(),
                Err(CommandError::Rejected {
                    code: "timeout",
                    ..
                })
            ));
            server
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"stopReason\":\"end_turn\"}}\n",
                )
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(client.prompt("s", "text", commands), complete);
        assert_eq!(result.unwrap(), RunOutcome::Completed);
        assert!(!String::from_utf8(client.writer)
            .unwrap()
            .contains("session/cancel"));
    }

    #[tokio::test]
    async fn completed_prompt_takes_precedence_over_queued_stop() {
        let (tx, commands) = mpsc::channel(1);
        let (request, reply) = CommandRequest::new(Instant::now() + Duration::from_secs(1));
        tx.send(Command::Stop(request)).await.unwrap();
        let response = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"stopReason\":\"end_turn\"}}\n";
        let mut client = Client::new(response.as_slice(), Vec::new(), tokio_io::sink());
        assert_eq!(
            client.prompt("s", "text", commands).await.unwrap(),
            RunOutcome::Completed
        );
        assert!(reply.await.is_err());
        assert!(!String::from_utf8(client.writer)
            .unwrap()
            .contains("session/cancel"));
    }

    #[tokio::test]
    async fn failed_cancel_write_is_not_acknowledged() {
        let (_server_output, reader) = tokio_io::duplex(1024);
        let (server_input, writer) = tokio_io::duplex(1024);
        let mut client = Client::new(BufReader::new(reader), writer, tokio_io::sink());
        let (tx, commands) = mpsc::channel(1);
        let disconnect = async {
            let mut server_input = BufReader::new(server_input);
            let mut prompt = String::new();
            server_input.read_line(&mut prompt).await.unwrap();
            assert!(prompt.contains("session/prompt"));
            drop(server_input);
            let (request, reply) = CommandRequest::new(Instant::now() + Duration::from_secs(1));
            tx.send(Command::Stop(request)).await.unwrap();
            assert!(matches!(
                reply.await.unwrap(),
                Err(CommandError::AcceptanceUnknown { .. })
            ));
        };
        let (result, ()) = tokio::join!(client.prompt("s", "text", commands), disconnect);
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains("session/cancel"));
    }

    #[tokio::test]
    async fn requires_a_matching_well_formed_final_response() {
        for frame in [
            r#"{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}"#,
            r#"{"jsonrpc":"2.0","id":"1","result":{"stopReason":"end_turn"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":0,"message":"x"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"unknown"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":false}"#,
            r#"{"jsonrpc":"2.0","id":true,"method":"extension"}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{}}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text"}}}}"#,
            "raw log",
        ] {
            let input = format!("{frame}\n");
            let mut client = Client::new(input.as_bytes(), Vec::new(), Vec::new());
            let error = client.prompt("s", "text", no_commands()).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{frame}: {error}");
            assert!(client.output.is_empty());
        }
    }

    #[test]
    fn reports_the_expected_response_id() {
        let error = decode_response(json!({"id": 9, "result": {}}), 7).unwrap_err();
        assert_eq!(error.to_string(), "expected JSON-RPC response ID 7");
    }

    #[tokio::test]
    async fn maps_all_v1_stop_reasons_and_keeps_extra_fields_compatible() {
        for reason in [
            "end_turn",
            "max_tokens",
            "max_turn_requests",
            "refusal",
            "cancelled",
        ] {
            let input = format!(
                "{}\n",
                json!({"jsonrpc":"2.0","id":1,"result":{"stopReason":reason,"extra":1}})
            );
            let mut client = Client::new(input.as_bytes(), Vec::new(), Vec::new());
            let expected = if reason == "cancelled" {
                RunOutcome::Aborted
            } else {
                RunOutcome::Completed
            };
            assert_eq!(
                client.prompt("s", "text", no_commands()).await.unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn an_unterminated_response_does_not_complete_the_turn() {
        let input = br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#;
        let mut client = Client::new(input.as_slice(), Vec::new(), Vec::new());
        let error = client.prompt("s", "text", no_commands()).await.unwrap_err();
        assert!(error.to_string().contains("unterminated"));
    }

    #[test]
    fn parse_resume_support_from_session_capabilities() {
        for (resume, expected) in [
            (json!({}), true),
            (json!({"_meta":{"x":1}}), true),
            (json!(true), true),
            (json!(false), false),
            (Value::Null, false),
        ] {
            let result = json!({"agentCapabilities":{"sessionCapabilities":{"resume":resume}}});
            assert_eq!(parse_session_resume(&result).unwrap(), expected, "{result}");
        }
        for capabilities in [
            Value::Null,
            json!({}),
            json!({"sessionCapabilities":null}),
            json!({"loadSession":true,"sessionCapabilities":{"load":{}}}),
        ] {
            assert!(!parse_session_resume(&json!({"agentCapabilities": capabilities})).unwrap());
        }
    }

    #[test]
    fn reject_malformed_resume_capabilities() {
        for capabilities in [
            json!([]),
            json!({"sessionCapabilities":"bad"}),
            json!({"sessionCapabilities":{"resume":"yes"}}),
            json!({"sessionCapabilities":{"resume":[]}}),
        ] {
            let result = json!({"agentCapabilities":capabilities});
            assert_eq!(
                parse_session_resume(&result).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[tokio::test]
    async fn resume_session_sends_saved_id_cwd_and_mcp_servers_and_validates_response() {
        for result in [
            json!({}),
            json!({"configOptions":[],"_meta":{"ok":true}}),
            json!({"sessionId":"ses-雪"}),
        ] {
            let input = format!(
                "{}\n{}\n",
                json!({
                    "jsonrpc":"2.0",
                    "method":"session/update",
                    "params":{
                        "sessionId":"ses-雪",
                        "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"history"}}
                    }
                }),
                json!({"jsonrpc":"2.0","id":1,"result":result}),
            );
            let mut sent = Vec::new();
            let mut client = Client::new(input.as_bytes(), &mut sent, Vec::new());
            client
                .resume_session(
                    "ses-雪",
                    Path::new("/repo/worktree"),
                    &AgentRunOptions::default(),
                )
                .await
                .unwrap();
            assert!(client.output.is_empty());
            let request: Value = serde_json::from_slice(&sent).unwrap();
            assert_eq!(
                request,
                json!({
                    "jsonrpc":"2.0",
                    "id":1,
                    "method":"session/resume",
                    "params":{"sessionId":"ses-雪","cwd":"/repo/worktree","mcpServers":[]}
                })
            );
        }
    }

    #[tokio::test]
    async fn reject_invalid_resume_responses() {
        for bad_result in [
            json!(null),
            json!([]),
            json!("ok"),
            json!({"sessionId":"other"}),
            json!({"sessionId":null}),
        ] {
            let input = format!("{}\n", json!({"jsonrpc":"2.0","id":1,"result":bad_result}));
            let mut client = Client::new(input.as_bytes(), Vec::new(), Vec::new());
            let error = client
                .resume_session("ses-雪", Path::new("/repo"), &AgentRunOptions::default())
                .await
                .unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{bad_result}: {error}"
            );
        }
    }

    #[test]
    fn find_select_option_maps_category_and_validates_structure() {
        let options = json!([
            {"id":"mode","category":"mode","type":"select","currentValue":"code"},
            {"id":"auto","category":null,"type":"boolean","currentValue":true},
            {"id":"model_toggle","category":"model","type":"boolean","currentValue":false},
            {"id":"selected_model","category":"model","type":"select","currentValue":"gemini-4-flash"},
            {"id":"thinking","category":"thought_level","type":"select","currentValue":"medium"}
        ]);

        assert_eq!(
            find_select_option(&options, "model").unwrap(),
            ("selected_model", "gemini-4-flash")
        );
        assert_eq!(
            find_select_option(&options, "thought_level").unwrap(),
            ("thinking", "medium")
        );

        for missing in [
            Value::Null,
            json!([]),
            json!([{"id":"mode","category":"mode","type":"select","currentValue":"a"}]),
            json!([{"id":"m","category":"model","type":"boolean","currentValue":true}]),
        ] {
            let error = find_select_option(&missing, "model").unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::Unsupported,
                "{missing}: {error}"
            );
        }

        for malformed in [
            json!("bad"),
            json!([
                {"id":"m1","category":"model","type":"select","currentValue":"a"},
                {"id":"m2","category":"model","type":"select","currentValue":"a"}
            ]),
            json!([{"id":" ","category":"model","type":"select","currentValue":"a"}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":1}]),
        ] {
            let error = find_select_option(&malformed, "model").unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{malformed}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn apply_config_options_always_sets_model_then_refreshed_effort() {
        use crate::agent::ReasoningEffort;

        let initial = json!([
            {"id":"selected_model","category":"model","type":"select","currentValue":"gemini-4-neon"}
        ]);
        let after_model = json!([
            {"id":"selected_model","category":"model","type":"select","currentValue":"gemini-4-neon"},
            {"id":"neon_thought","category":"thought_level","type":"select","currentValue":"high"}
        ]);
        let input = [
            json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses-1","configOptions":initial}}),
            json!({
                "jsonrpc":"2.0",
                "method":"session/update",
                "params":{
                    "sessionId":"ses-1",
                    "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"noise"}}
                }
            }),
            json!({"jsonrpc":"2.0","id":2,"result":{"configOptions":after_model}}),
            json!({"jsonrpc":"2.0","id":3,"result":{"configOptions":after_model}}),
        ]
        .map(|frame| format!("{frame}\n"))
        .concat();
        let options = AgentRunOptions {
            model: Some("gemini-4-neon".into()),
            reasoning_effort: Some(ReasoningEffort::High),
        };
        let mut sent = Vec::new();
        let mut client = Client::new(input.as_bytes(), &mut sent, Vec::new());
        assert_eq!(
            client
                .new_session(Path::new("/repo"), &options)
                .await
                .unwrap(),
            "ses-1"
        );
        assert!(client.output.is_empty());
        let requests: Vec<Value> = String::from_utf8(sent)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            requests,
            [
                json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/repo","mcpServers":[]}}),
                json!({"jsonrpc":"2.0","id":2,"method":"session/set_config_option","params":{"sessionId":"ses-1","configId":"selected_model","value":"gemini-4-neon"}}),
                json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"ses-1","configId":"neon_thought","value":"high"}}),
            ]
        );
    }

    #[tokio::test]
    async fn apply_config_options_rejects_rpc_errors_malformed_responses_and_mismatches() {
        use crate::agent::ReasoningEffort;

        let initial = json!([
            {"id":"selected_model","category":"model","type":"select","currentValue":"basic"},
            {"id":"thinking","category":"thought_level","type":"select","currentValue":"low"}
        ]);
        let options = AgentRunOptions {
            model: Some("gemini-4-neon".into()),
            reasoning_effort: Some(ReasoningEffort::High),
        };
        let cases = [
            (
                vec![
                    json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses-1","configOptions":initial}}),
                    json!({"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"private server message"}}),
                ],
                "-32602",
            ),
            (
                vec![
                    json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses-1","configOptions":initial}}),
                    json!({"jsonrpc":"2.0","id":2,"result":{}}),
                ],
                "expected configOptions array",
            ),
            (
                vec![
                    json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses-1","configOptions":initial}}),
                    json!({"jsonrpc":"2.0","id":2,"result":{"configOptions":[
                        {"id":"selected_model","category":"model","type":"select","currentValue":"gemini-4-neon"},
                        {"id":"thinking","category":"thought_level","type":"select","currentValue":"low"}
                    ]}}),
                    json!({"jsonrpc":"2.0","id":3,"result":{"configOptions":[
                        {"id":"selected_model","category":"model","type":"select","currentValue":"private-reverted"},
                        {"id":"thinking","category":"thought_level","type":"select","currentValue":"high"}
                    ]}}),
                ],
                "did not apply model",
            ),
        ];
        for (frames, detail) in cases {
            let input: String = frames.into_iter().map(|f| format!("{f}\n")).collect();
            let mut client = Client::new(input.as_bytes(), Vec::new(), Vec::new());
            let error = client
                .new_session(Path::new("/repo"), &options)
                .await
                .unwrap_err();
            let text = error.to_string();
            assert!(
                text.contains("session/set_config_option:") && text.contains(detail),
                "{text}"
            );
            assert!(!text.contains("private"), "{text}");
        }
    }
}
