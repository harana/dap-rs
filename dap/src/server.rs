use std::collections::VecDeque;
use std::fmt::Debug;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::sync::{Arc, Mutex};

use serde_json;

use crate::{
  base_message::{BaseMessage, Received, Sendable},
  errors::{DeserializationError, ServerError},
  events::Event,
  requests::Request,
  responses::Response,
  reverse_requests::{ReverseRequest, ReverseResponse},
};

#[derive(Debug)]
enum ServerState {
  /// Expecting a header
  Header,
  /// Expecting content
  Content,
}

/// Handles message encoding and decoding of messages.
///
/// The `Server` is responsible for reading the incoming bytestream and constructing deserialized
/// requests from it, as well as constructing and serializing outgoing messages.
pub struct Server<R: Read, W: Write> {
  input_buffer: BufReader<R>,

  /// Answers to reverse requests that arrived while [`Server::poll_request`] was waiting
  /// for the next request. Drain them with [`Server::next_reverse_response`].
  reverse_responses: VecDeque<ReverseResponse>,

  /// A sharable `ServerOutput` object for sending messages and events from
  /// other threads.
  pub output: Arc<Mutex<ServerOutput<W>>>,
}

/// Handles emission of messages through the connection.
///
/// `ServerOutput` is responsible for sending messages to the connection.
/// It's only accessible through a mutex that can be shared with other
/// threads. This makes it possible to send e.g. events while the server is
/// blocked polling requests.
pub struct ServerOutput<W: Write> {
  output_buffer: BufWriter<W>,
  sequence_number: i64,
}

impl<R: Read, W: Write> Server<R, W> {
  /// Construct a new Server using the given input and output streams.
  pub fn new(input: BufReader<R>, output: BufWriter<W>) -> Self {
    let server_output = Arc::new(Mutex::new(ServerOutput {
      output_buffer: output,
      sequence_number: 0,
    }));

    Self {
      input_buffer: input,
      reverse_responses: VecDeque::new(),
      output: server_output,
    }
  }

  /// Wait for a request from the development tool.
  ///
  /// Answers to reverse requests that arrive in the meantime are buffered and can be
  /// retrieved with [`Server::next_reverse_response`]. Use [`Server::poll`] instead to
  /// receive both kinds of message in the order they arrive.
  pub fn poll_request(&mut self) -> Result<Option<Request>, ServerError> {
    loop {
      match self.poll()? {
        Some(Received::Request(request)) => return Ok(Some(request)),
        Some(Received::Response(response)) => self.reverse_responses.push_back(response),
        None => return Ok(None),
      }
    }
  }

  /// Take the next buffered answer to a reverse request, if there is one.
  ///
  /// Correlate it with the request that caused it through `ReverseResponse::request_seq`,
  /// which matches the `seq` of the [`ReverseRequest`] that was sent.
  pub fn next_reverse_response(&mut self) -> Option<ReverseResponse> {
    self.reverse_responses.pop_front()
  }

  /// Wait for the next message from the development tool.
  ///
  /// This will start reading the `input` buffer that is passed to it and will try to interpret
  /// the incoming bytes according to the DAP protocol. The message is either a request, or the
  /// client's answer to a reverse request this adapter sent earlier. `Ok(None)` means the
  /// input stream ended.
  pub fn poll(&mut self) -> Result<Option<Received>, ServerError> {
    let mut state = ServerState::Header;
    let mut buffer = String::new();
    let mut content_length: usize = 0;

    loop {
      match self.input_buffer.read_line(&mut buffer) {
        Ok(read_size) => {
          if read_size == 0 {
            break Ok(None);
          }
          match state {
            ServerState::Header => {
              let parts: Vec<&str> = buffer.trim_end().split(':').collect();
              if parts.len() == 2 {
                match parts[0] {
                  "Content-Length" => {
                    content_length = match parts[1].trim().parse() {
                      Ok(val) => val,
                      Err(_) => return Err(ServerError::HeaderParseError { line: buffer }),
                    };
                    buffer.clear();
                    buffer.reserve(content_length);
                    state = ServerState::Content;
                  }
                  other => {
                    return Err(ServerError::UnknownHeader {
                      header: other.to_string(),
                    })
                  }
                }
              } else {
                return Err(ServerError::HeaderParseError { line: buffer });
              }
            }
            ServerState::Content => {
              buffer.clear();
              let mut content = vec![0; content_length];
              self
                .input_buffer
                .read_exact(content.as_mut_slice())
                .map_err(ServerError::IoError)?;

              let content = std::str::from_utf8(content.as_slice())
                .map_err(|e| ServerError::ParseError(DeserializationError::DecodingError(e)))?;
              let message: Received = serde_json::from_str(content)
                .map_err(|e| ServerError::ParseError(DeserializationError::SerdeError(e)))?;
              return Ok(Some(message));
            }
          }
        }
        Err(e) => return Err(ServerError::IoError(e)),
      }
    }
  }

  pub fn send(&mut self, body: Sendable) -> Result<(), ServerError> {
    let mut output = self
      .output
      .lock()
      .map_err(|_| ServerError::OutputLockError)?;
    output.send(body)
  }

  pub fn respond(&mut self, response: Response) -> Result<(), ServerError> {
    self.send(Sendable::Response(response))
  }

  pub fn send_event(&mut self, event: Event) -> Result<(), ServerError> {
    self.send(Sendable::Event(event))
  }

  pub fn send_reverse_request(&mut self, request: ReverseRequest) -> Result<(), ServerError> {
    self.send(Sendable::ReverseRequest(request))
  }
}

impl<W: Write> ServerOutput<W> {
  pub fn send(&mut self, body: Sendable) -> Result<(), ServerError> {
    self.sequence_number += 1;

    let message = BaseMessage {
      seq: self.sequence_number,
      message: body,
    };

    let resp_json = serde_json::to_string(&message).map_err(ServerError::SerializationError)?;
    write!(
      self.output_buffer,
      "Content-Length: {}\r\n\r\n",
      resp_json.len()
    )
    .map_err(ServerError::IoError)?;

    write!(self.output_buffer, "{}\r\n", resp_json).map_err(ServerError::IoError)?;
    self.output_buffer.flush().map_err(ServerError::IoError)?;
    Ok(())
  }

  pub fn respond(&mut self, response: Response) -> Result<(), ServerError> {
    self.send(Sendable::Response(response))
  }

  pub fn send_event(&mut self, event: Event) -> Result<(), ServerError> {
    self.send(Sendable::Event(event))
  }

  pub fn send_reverse_request(&mut self, request: ReverseRequest) -> Result<(), ServerError> {
    self.send(Sendable::ReverseRequest(request))
  }
}

#[cfg(test)]
mod tests {

  use std::io::Cursor;

  use super::*;
  use crate::requests::{Command, LaunchOrAttachRequestArguments, RestartArguments};
  use crate::reverse_requests::ReverseResponseBody;

  /// Wraps message bodies in the protocol's `Content-Length` framing.
  fn framed(messages: &[&str]) -> String {
    messages
      .iter()
      .map(|body| format!("Content-Length: {}\r\n\r\n{body}", body.len()))
      .collect()
  }

  fn server_over(input: String) -> Server<Cursor<Vec<u8>>, Vec<u8>> {
    Server::new(
      BufReader::new(Cursor::new(input.into_bytes())),
      BufWriter::new(Vec::new()),
    )
  }

  fn simulate_poll_request(body: &str) -> Request {
    server_over(framed(&[body]))
      .poll_request()
      .unwrap()
      .unwrap()
  }

  #[test]
  fn test_server_init_request() {
    let req = simulate_poll_request("{\"seq\": 152,\"type\": \"request\",\"command\": \"initialize\",\"arguments\": {\"adapterID\": \"0001e357-72c7-4f03-ae8f-c5b54bd8dabf\", \"clientName\": \"Some Cool Editor\"}}");

    assert_eq!(req.seq, 152);
    assert!(matches!(req.command, Command::Initialize { .. }));
  }

  #[test]
  fn test_server_restart_request() {
    // The `restart` request may arrive without arguments at all.
    let req =
      simulate_poll_request("{\"seq\": 152,\"type\": \"request\",\"command\": \"restart\"}");
    assert!(matches!(req.command, Command::Restart(None)));

    // Restarting a launch request
    let req = simulate_poll_request("{\"seq\": 152,\"type\": \"request\",\"command\": \"restart\",\"arguments\": {\"arguments\": {\"noDebug\":true}}}");
    assert!(matches!(
      req.command,
      Command::Restart(Some(RestartArguments {
        arguments: Some(LaunchOrAttachRequestArguments::Launch(_))
      }))
    ));
  }

  #[test]
  fn test_server_reverse_response() {
    // An answer to a reverse request does not end the wait for the next request.
    let mut server = server_over(framed(&[
      "{\"seq\": 3,\"type\": \"response\",\"request_seq\": 2,\"success\": true,\"command\": \"runInTerminal\",\"body\": {\"processId\": 7}}",
      "{\"seq\": 4,\"type\": \"request\",\"command\": \"threads\"}",
    ]));

    let req = server.poll_request().unwrap().unwrap();
    assert!(matches!(req.command, Command::Threads));

    let response = server.next_reverse_response().unwrap();
    assert_eq!(response.request_seq, 2);
    assert!(matches!(
      response.body,
      Some(ReverseResponseBody::RunInTerminal(_))
    ));
    assert!(server.next_reverse_response().is_none());
  }
}
