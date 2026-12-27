use std::io;
use std::path::Path;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use super::RunOutcome;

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

#[derive(Debug)]
pub(super) struct SelectConfigOption {
    pub(super) id: String,
    pub(super) current_value: String,
    pub(super) values: Vec<String>,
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
            session_resume: parse_session_resume(&result)?,
        })
    }

    pub(super) async fn new_session(&mut self, cwd: &Path) -> io::Result<(String, Option<Value>)> {
        let cwd = encode_cwd_as_utf8(cwd)?;
        let result = self
            .request("session/new", json!({"cwd":cwd, "mcpServers":[]}), None)
            .await?;
        let session_id = result["sessionId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid("expected a nonempty sessionId"))?
            .to_owned();
        Ok((session_id, result.get("configOptions").cloned()))
    }

    pub(super) async fn resume_session(
        &mut self,
        session: &str,
        cwd: &Path,
    ) -> io::Result<Option<Value>> {
        let cwd = encode_cwd_as_utf8(cwd)?;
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
        Ok(result.get("configOptions").cloned())
    }

    pub(super) async fn set_config_option(
        &mut self,
        session: &str,
        config_id: &str,
        value: &str,
    ) -> io::Result<Value> {
        let result = self
            .request(
                "session/set_config_option",
                json!({"sessionId":session, "configId":config_id, "value":value}),
                None,
            )
            .await?;
        let result = result
            .as_object()
            .ok_or_else(|| invalid("expected a JSON object from session/set_config_option"))?;
        let options = result
            .get("configOptions")
            .filter(|options| options.is_array())
            .ok_or_else(|| {
                invalid("expected configOptions array from session/set_config_option")
            })?;
        Ok(options.clone())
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

pub(super) fn find_select_option(
    config_options: Option<&Value>,
    category: &str,
) -> io::Result<SelectConfigOption> {
    let Some(options) = config_options.filter(|value| !value.is_null()) else {
        return Err(unsupported_config_category(category));
    };
    let entries = options
        .as_array()
        .ok_or_else(|| invalid("expected configOptions to be an array"))?;
    let mut found = None;
    for entry in entries {
        let object = entry
            .as_object()
            .ok_or_else(|| invalid("expected each configOptions entry to be an object"))?;
        let Some(entry_category) = object.get("category").filter(|value| !value.is_null()) else {
            continue;
        };
        let entry_category = entry_category
            .as_str()
            .ok_or_else(|| invalid("expected configOptions category to be a string"))?;
        if entry_category != category {
            continue;
        }
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("expected configOptions type to be a string"))?;
        if kind != "select" {
            continue;
        }
        if found.is_some() {
            return Err(invalid(format!(
                "server advertised multiple {category} configOptions"
            )));
        }
        found = Some(parse_select_option(object)?);
    }
    found.ok_or_else(|| unsupported_config_category(category))
}

fn unsupported_config_category(category: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("server does not advertise a selectable {category} config option"),
    )
}

fn parse_select_option(object: &serde_json::Map<String, Value>) -> io::Result<SelectConfigOption> {
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid("expected a nonempty configOptions id"))?
        .to_owned();
    let current_value = object
        .get("currentValue")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("expected configOptions currentValue to be a string"))?
        .to_owned();
    let choices = object
        .get("options")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("expected configOptions options to be an array"))?;
    Ok(SelectConfigOption {
        id,
        current_value,
        values: parse_select_values(choices)?,
    })
}

fn parse_select_values(options: &[Value]) -> io::Result<Vec<String>> {
    let Some(first) = options.first() else {
        return Ok(Vec::new());
    };
    let first = first
        .as_object()
        .ok_or_else(|| invalid("expected configOptions choice to be an object"))?;
    if !first.contains_key("options") {
        return options.iter().map(parse_select_value).collect();
    }
    let mut values = Vec::new();
    for group in options {
        let group = group
            .as_object()
            .ok_or_else(|| invalid("expected configOptions group to be an object"))?;
        if group.contains_key("value") || !group.get("group").is_some_and(Value::is_string) {
            return Err(invalid("expected grouped configOptions entries"));
        }
        let choices = group
            .get("options")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("expected configOptions group options to be an array"))?;
        for choice in choices {
            values.push(parse_select_value(choice)?);
        }
    }
    Ok(values)
}

fn parse_select_value(choice: &Value) -> io::Result<String> {
    let choice = choice
        .as_object()
        .ok_or_else(|| invalid("expected configOptions choice to be an object"))?;
    if choice.contains_key("options") {
        return Err(invalid("cannot mix flat and grouped configOptions choices"));
    }
    choice
        .get("value")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid("expected configOptions choice value to be a string"))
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
            let config_options = client
                .resume_session("ses-雪", Path::new("/repo/worktree"))
                .await
                .unwrap();
            assert_eq!(config_options, result.get("configOptions").cloned());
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

    #[test]
    fn find_select_option_supports_flat_and_grouped_choices() {
        let options = json!([
            {"id":"mode","category":"mode","type":"select","currentValue":"code","options":[{"value":"code","name":"Code"}]},
            {"id":"auto","category":null,"type":"boolean","currentValue":true},
            {"id":"model_toggle","category":"model","type":"boolean","currentValue":false},
            {
                "id":"selected_model",
                "category":"model",
                "type":"select",
                "currentValue":"gemini-4-flash",
                "options":[
                    {"group":"empty","name":"Empty","options":[]},
                    {"group":"google","name":"Google","options":[
                        {"value":"gemini-4-flash","name":"Flash"},
                        {"value":"gemini-4-neon","name":"Neon"}
                    ]}
                ]
            },
            {
                "id":"thinking",
                "category":"thought_level",
                "type":"select",
                "currentValue":"medium",
                "options":[
                    {"value":"low","name":"Low"},
                    {"value":"medium","name":"Medium"},
                    {"value":"high","name":"High"}
                ]
            }
        ]);

        let model = find_select_option(Some(&options), "model").unwrap();
        assert_eq!(model.id, "selected_model");
        assert_eq!(model.current_value, "gemini-4-flash");
        assert_eq!(model.values, ["gemini-4-flash", "gemini-4-neon"]);

        let effort = find_select_option(Some(&options), "thought_level").unwrap();
        assert_eq!(effort.id, "thinking");
        assert_eq!(effort.current_value, "medium");
        assert_eq!(effort.values, ["low", "medium", "high"]);
    }

    #[test]
    fn find_select_option_rejects_missing_and_malformed_config_options() {
        for missing in [
            None,
            Some(Value::Null),
            Some(json!([])),
            Some(
                json!([{"id":"mode","category":"mode","type":"select","currentValue":"a","options":[]}]),
            ),
            Some(json!([{"id":"m","category":"model","type":"boolean","currentValue":true}])),
        ] {
            let error = find_select_option(missing.as_ref(), "model").unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::Unsupported,
                "{missing:?}: {error}"
            );
        }

        for malformed in [
            json!("bad"),
            json!([123]),
            json!([{"category":1,"type":"select"}]),
            json!([{"category":"model","type":1}]),
            json!([
                {"id":"m1","category":"model","type":"select","currentValue":"a","options":[]},
                {"id":"m2","category":"model","type":"select","currentValue":"a","options":[]}
            ]),
            json!([{"id":" ","category":"model","type":"select","currentValue":"a","options":[]}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":1,"options":[]}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":"a","options":{}}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":"a","options":[
                {"value":"a","name":"A"},
                {"group":"g","name":"G","options":[{"value":"b","name":"B"}]}
            ]}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":"a","options":[
                {"group":"g","name":"G","options":[{"value":"b","name":"B"}]},
                {"value":"a","name":"A"}
            ]}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":"a","options":[
                {"name":"Missing group key","options":[{"value":"b","name":"B"}]}
            ]}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":"a","options":[
                {"group":"g","name":"G","options":"not-an-array"}
            ]}]),
            json!([{"id":"m","category":"model","type":"select","currentValue":"a","options":[
                {"name":"Missing value"}
            ]}]),
        ] {
            let error = find_select_option(Some(&malformed), "model").unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{malformed}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn set_config_option_sends_params_ignores_updates_and_validates_response() {
        let updated = json!([{
            "id":"selected_model",
            "category":"model",
            "type":"select",
            "currentValue":"gemini-4-neon",
            "options":[{"value":"gemini-4-neon","name":"Neon"}]
        }]);
        let input = format!(
            "{}\n{}\n{}\n",
            json!({
                "jsonrpc":"2.0",
                "method":"session/update",
                "params":{
                    "sessionId":"ses-雪",
                    "update":{"sessionUpdate":"config_option_update","configOptions":updated}
                }
            }),
            json!({
                "jsonrpc":"2.0",
                "method":"session/update",
                "params":{
                    "sessionId":"ses-雪",
                    "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"pre-prompt"}}
                }
            }),
            json!({"jsonrpc":"2.0","id":1,"result":{"configOptions":updated}}),
        );
        let mut sent = Vec::new();
        let mut client = Client::new(input.as_bytes(), &mut sent, Vec::new());
        let returned = client
            .set_config_option("ses-雪", "selected_model", "gemini-4-neon")
            .await
            .unwrap();
        assert_eq!(returned, updated);
        assert!(client.output.is_empty());
        let request: Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(
            request,
            json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"session/set_config_option",
                "params":{"sessionId":"ses-雪","configId":"selected_model","value":"gemini-4-neon"}
            })
        );

        for bad_result in [
            json!(null),
            json!([]),
            json!({}),
            json!({"configOptions":null}),
            json!({"configOptions":{}}),
        ] {
            let input = format!("{}\n", json!({"jsonrpc":"2.0","id":1,"result":bad_result}));
            let mut client = Client::new(input.as_bytes(), Vec::new(), Vec::new());
            let error = client
                .set_config_option("ses-雪", "selected_model", "gemini-4-neon")
                .await
                .unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{bad_result}: {error}"
            );
        }

        let rpc_error = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"private server message"}})
        );
        let mut client = Client::new(rpc_error.as_bytes(), Vec::new(), Vec::new());
        let error = client
            .set_config_option("ses-雪", "selected_model", "gemini-4-neon")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("-32602"));
        assert!(!error.to_string().contains("private"));
    }
}
