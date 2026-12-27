use std::io;
use std::path::Path;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use super::RunOutcome;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ServerCapabilities {
    pub(super) session_resume: bool,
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
                None,
            )
            .await?;
        if result["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION) {
            return Err(invalid(format!(
                "expected protocolVersion {PROTOCOL_VERSION} from server"
            )));
        }
        Ok(ServerCapabilities {
            session_resume: advertises_session_resume(&result)?,
        })
    }

    pub(super) async fn new_session(&mut self, cwd: &Path) -> io::Result<String> {
        let cwd = utf8_cwd(cwd)?;
        let result = self
            .request("session/new", json!({"cwd":cwd, "mcpServers":[]}), None)
            .await?;
        Ok(result["sessionId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid("expected a nonempty sessionId"))?
            .to_owned())
    }

    pub(super) async fn resume_session(&mut self, session: &str, cwd: &Path) -> io::Result<()> {
        let cwd = utf8_cwd(cwd)?;
        let result = self
            .request(
                "session/resume",
                json!({"sessionId":session, "cwd":cwd, "mcpServers":[]}),
                None,
            )
            .await?;
        let result = result
            .as_object()
            .ok_or_else(|| invalid("expected a JSON object from session/resume"))?;
        if result
            .get("sessionId")
            .is_some_and(|returned| returned.as_str() != Some(session))
        {
            return Err(invalid(
                "server returned a different sessionId from session/resume",
            ));
        }
        Ok(())
    }

    pub(super) async fn prompt(&mut self, session: &str, text: &str) -> io::Result<RunOutcome> {
        let result = self
            .request(
                "session/prompt",
                json!({"sessionId":session, "prompt":[{"type":"text", "text":text}]}),
                Some(session),
            )
            .await?;
        match result["stopReason"].as_str() {
            Some("cancelled") => Ok(RunOutcome::Aborted),
            Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal") => {
                Ok(RunOutcome::Completed)
            }
            _ => Err(invalid("expected an ACP v1 stopReason")),
        }
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> io::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await?;
        let mut bytes = Vec::new();
        loop {
            let frame = self.read_frame(&mut bytes).await?;
            let Some(method) = frame.get("method") else {
                return decode_response(frame, id);
            };
            self.handle_method(method, &frame, session).await?;
        }
    }

    async fn read_frame(&mut self, bytes: &mut Vec<u8>) -> io::Result<Value> {
        bytes.clear();
        if self.reader.read_until(b'\n', bytes).await? == 0 {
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

fn utf8_cwd(cwd: &Path) -> io::Result<&str> {
    cwd.to_str()
        .ok_or_else(|| invalid("checkout path is not UTF-8"))
}

fn advertises_session_resume(result: &Value) -> io::Result<bool> {
    let Some(agent_capabilities) = non_null(result.get("agentCapabilities")) else {
        return Ok(false);
    };
    let agent_capabilities = agent_capabilities
        .as_object()
        .ok_or_else(|| invalid("expected agentCapabilities to be an object"))?;
    let Some(session_capabilities) = non_null(agent_capabilities.get("sessionCapabilities")) else {
        return Ok(false);
    };
    let session_capabilities = session_capabilities
        .as_object()
        .ok_or_else(|| invalid("expected sessionCapabilities to be an object"))?;
    match session_capabilities.get("resume") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Object(_)) | Some(Value::Bool(true)) => Ok(true),
        Some(_) => Err(invalid(
            "expected sessionCapabilities.resume to be an object",
        )),
    }
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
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

#[cfg(test)]
mod tests {
    use super::*;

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
            let error = client.prompt("s", "text").await.unwrap_err();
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
            assert_eq!(client.prompt("s", "text").await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn an_unterminated_response_does_not_complete_the_turn() {
        let input = br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#;
        let mut client = Client::new(input.as_slice(), Vec::new(), Vec::new());
        let error = client.prompt("s", "text").await.unwrap_err();
        assert!(error.to_string().contains("unterminated"));
    }

    #[tokio::test]
    async fn initialize_checks_advertised_session_resume_capability() {
        for (result, expected) in [
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{}}}}),
                true,
            ),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{"_meta":{"x":1}}}}}),
                true,
            ),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":true}}}),
                true,
            ),
            (json!({"protocolVersion":1}), false),
            (json!({"protocolVersion":1,"agentCapabilities":null}), false),
            (json!({"protocolVersion":1,"agentCapabilities":{}}), false),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                false,
            ),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":null}}),
                false,
            ),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{}}}),
                false,
            ),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"load":{},"fork":{}}}}),
                false,
            ),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":null}}}),
                false,
            ),
            (
                json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":false}}}),
                false,
            ),
        ] {
            let input = format!("{}\n", json!({"jsonrpc":"2.0","id":1,"result":result}));
            let mut client = Client::new(input.as_bytes(), Vec::new(), Vec::new());
            assert_eq!(
                client.initialize().await.unwrap(),
                ServerCapabilities {
                    session_resume: expected,
                },
                "{result}"
            );
        }

        for invalid_result in [
            json!({"protocolVersion":1,"agentCapabilities":[]}),
            json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":"bad"}}),
            json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":"yes"}}}),
            json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":[]}}}),
        ] {
            let input = format!(
                "{}\n",
                json!({"jsonrpc":"2.0","id":1,"result":invalid_result})
            );
            let mut client = Client::new(input.as_bytes(), Vec::new(), Vec::new());
            let error = client.initialize().await.unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{invalid_result}: {error}"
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
                .resume_session("ses-雪", Path::new("/repo/worktree"))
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
                .resume_session("ses-雪", Path::new("/repo"))
                .await
                .unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{bad_result}: {error}"
            );
        }
    }
}
