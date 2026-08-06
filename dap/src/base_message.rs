use serde::{Deserialize, Serialize};

use crate::{
  events::Event,
  requests::Request,
  responses::Response,
  reverse_requests::{ReverseRequest, ReverseResponse},
};

/// Represents the base protocol message, in which all other messages are wrapped.
///
/// Specification: [Base protocol](https://microsoft.github.io/debug-adapter-protocol/specification)
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BaseMessage {
  /// Sequence number of the message. The `seq` for
  /// the first message is 1, and for each message is incremented by 1.
  pub seq: i64,
  #[serde(flatten)]
  pub message: Sendable,
}

/// A message a debug adapter sends to the client.
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "type")]
pub enum Sendable {
  Response(Response),
  Event(Event),
  #[serde(rename = "request")]
  ReverseRequest(ReverseRequest),
}

/// A message a debug adapter receives from the client: either a request, or the answer to a
/// reverse request the adapter sent earlier.
///
/// Requests are much larger than reverse responses, but boxing them would put every polled
/// request behind an allocation for the sake of the rarer variant.
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "type")]
pub enum Received {
  Request(Request),
  /// The client's answer to a [`ReverseRequest`]. Correlate it with the request that caused
  /// it through `ReverseResponse::request_seq`.
  Response(ReverseResponse),
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::reverse_requests::{
    ReverseCommand, ReverseResponseBody, RunInTerminalRequestArguments,
  };

  #[test]
  fn test_message_serialize() {
    let message = BaseMessage {
      seq: 10,
      message: Sendable::Event(Event::Initialized),
    };
    let json = serde_json::to_string(&message).unwrap();

    let expected = "{\"seq\":10,\"type\":\"event\",\"event\":\"initialized\"}";
    assert_eq!(json, expected);
  }

  #[test]
  fn test_reverse_request_serialize() {
    let message = BaseMessage {
      seq: 3,
      message: Sendable::ReverseRequest(ReverseRequest {
        seq: 3,
        command: ReverseCommand::RunInTerminal(RunInTerminalRequestArguments {
          cwd: "/tmp".to_string(),
          args: vec!["gdb".to_string()],
          ..Default::default()
        }),
      }),
    };
    let json = serde_json::to_value(&message).unwrap();

    assert_eq!(json["type"], "request");
    assert_eq!(json["command"], "runInTerminal");
    assert_eq!(json["arguments"]["cwd"], "/tmp");
  }

  #[test]
  fn test_response_deserialize() {
    let message: BaseMessage = serde_json::from_str(
      r#"{"seq": 1, "type": "response", "request_seq": 1, "success": true,
          "command": "initialize", "body": {"supportsConfigurationDoneRequest": true}}"#,
    )
    .unwrap();
    match message.message {
      Sendable::Response(response) => {
        assert!(response.success);
        match response.body {
          Some(crate::responses::ResponseBody::Initialize(capabilities)) => {
            assert_eq!(capabilities.supports_configuration_done_request, Some(true))
          }
          other => panic!("unexpected body: {other:?}"),
        }
      }
      other => panic!("unexpected message: {other:?}"),
    }
  }

  #[test]
  fn test_error_response_deserialize() {
    // A failed request has no typed body: the specification puts the structured error there
    // instead, and it must not be mistaken for the response of the command.
    let message: BaseMessage = serde_json::from_str(
      r#"{"seq": 1, "type": "response", "request_seq": 1, "success": false,
          "command": "initialize", "message": "unsupported",
          "body": {"error": {"id": 3, "format": "adapter does not support {what}",
                             "variables": {"what": "this"}}}}"#,
    )
    .unwrap();
    match message.message {
      Sendable::Response(response) => {
        assert!(!response.success);
        assert!(response.body.is_none());
        assert_eq!(response.command.as_deref(), Some("initialize"));
        let error = response.error.expect("structured error");
        assert_eq!(error.format, "adapter does not support {what}");
        assert_eq!(error.id, 3);
      }
      other => panic!("unexpected message: {other:?}"),
    }
  }

  #[test]
  fn test_error_response_serialize() {
    let request: Request =
      serde_json::from_str(r#"{"seq": 4, "type": "request", "command": "threads"}"#).unwrap();
    let message = BaseMessage {
      seq: 7,
      message: Sendable::Response(Response {
        error: Some(crate::types::Message {
          id: 1,
          format: "no threads".to_string(),
          ..Default::default()
        }),
        ..request.error("failed")
      }),
    };
    let json = serde_json::to_value(&message).unwrap();

    assert_eq!(json["type"], "response");
    assert_eq!(json["request_seq"], 4);
    assert_eq!(json["success"], false);
    // The command is required on every response, including the ones without a body.
    assert_eq!(json["command"], "threads");
    assert_eq!(json["message"], "failed");
    assert_eq!(json["body"]["error"]["format"], "no threads");
  }

  #[test]
  fn test_received_deserialize() {
    let request: Received =
      serde_json::from_str(r#"{"seq": 1, "type": "request", "command": "threads"}"#).unwrap();
    assert!(matches!(request, Received::Request(_)));

    let response: Received = serde_json::from_str(
      r#"{"seq": 2, "type": "response", "request_seq": 3, "success": true,
          "command": "runInTerminal", "body": {"processId": 42}}"#,
    )
    .unwrap();
    match response {
      Received::Response(response) => {
        assert_eq!(response.request_seq, 3);
        assert!(response.success);
        match response.body {
          Some(ReverseResponseBody::RunInTerminal(body)) => {
            assert_eq!(body.process_id, Some(42))
          }
          other => panic!("unexpected body: {other:?}"),
        }
      }
      other => panic!("unexpected message: {other:?}"),
    }
  }
}
