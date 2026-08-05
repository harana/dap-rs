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
