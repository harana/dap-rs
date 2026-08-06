//! An end-to-end DAP client that drives [`lldb-dap`] with the types from this crate.
//!
//! The example spawns `lldb-dap`, negotiates capabilities, sets a source breakpoint and
//! then either launches a program or attaches to one that is already running:
//!
//! ```sh
//! # Debug a program from the start:
//! cargo run --example lldb-dap-client -- launch <program> <source-file> <line>
//!
//! # Attach to a running process:
//! cargo run --example lldb-dap-client -- attach <pid> <source-file> <line>
//! ```
//!
//! Whenever the breakpoint is hit, the stack trace is printed and the program is resumed.
//! After three hits the session is disconnected: a launched program is terminated, an
//! attached program is left running.
//!
//! Set `LLDB_DAP` to the adapter binary if it is not called `lldb-dap` on your system
//! (e.g. `LLDB_DAP=lldb-dap-18`).
//!
//! [`lldb-dap`]: https://github.com/llvm/llvm-project/tree/main/lldb/tools/lldb-dap

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command as ProcessCommand, Stdio};

use serde_json::json;

use dap::base_message::{BaseMessage, Sendable};
use dap::prelude::*;

type DynResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A minimal DAP client: frames outgoing requests and decodes incoming messages.
///
/// The crate's protocol types serialize in both directions, so the same `Request`,
/// `Response` and `Event` types the [`Server`] uses to implement an adapter also let a
/// client talk to one.
///
/// Responses and events arrive in whatever order suits the adapter (lldb-dap for
/// example answers `launch` only after `configurationDone`), so both are buffered and
/// consumed with [`Client::wait_for_response`] and [`Client::next_event`].
struct Client {
  adapter: Child,
  stdin: ChildStdin,
  stdout: BufReader<ChildStdout>,
  seq: i64,
  responses: Vec<Response>,
  events: VecDeque<Event>,
}

impl Client {
  fn spawn(adapter: &str) -> DynResult<Self> {
    let mut child = ProcessCommand::new(adapter)
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .spawn()
      .map_err(|e| format!("could not start {adapter}: {e}"))?;
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    Ok(Self {
      adapter: child,
      stdin,
      stdout,
      seq: 0,
      responses: Vec::new(),
      events: VecDeque::new(),
    })
  }

  /// Send a request to the adapter. Returns the sequence number that the adapter's
  /// response will carry in its `request_seq` field.
  fn send(&mut self, command: Command) -> DynResult<i64> {
    self.seq += 1;
    let mut message = serde_json::to_value(Request {
      seq: self.seq,
      command,
    })?;
    let fields = message.as_object_mut().unwrap();
    fields.insert("type".to_string(), json!("request"));
    // Commands whose arguments are optional serialize them as `null` when there are none;
    // leaving the key out entirely is what adapters with a strict parser expect.
    if fields.get("arguments") == Some(&serde_json::Value::Null) {
      fields.remove("arguments");
    }
    let payload = message.to_string();
    write!(
      self.stdin,
      "Content-Length: {}\r\n\r\n{payload}",
      payload.len()
    )?;
    self.stdin.flush()?;
    Ok(self.seq)
  }

  /// Read one message from the adapter and sort it into the right buffer.
  fn pump(&mut self) -> DynResult<()> {
    let mut content_length = 0;
    loop {
      let mut line = String::new();
      if self.stdout.read_line(&mut line)? == 0 {
        return Err("adapter closed the connection".into());
      }
      match line.trim_end().split_once(':') {
        Some(("Content-Length", value)) => content_length = value.trim().parse()?,
        Some(_) => {}  // ignore other headers
        None => break, // empty line: headers are done
      }
    }
    let mut content = vec![0; content_length];
    self.stdout.read_exact(&mut content)?;

    let message: BaseMessage = serde_json::from_slice(&content)?;
    match message.message {
      Sendable::Response(response) => self.responses.push(response),
      Sendable::Event(event) => self.events.push_back(event),
      Sendable::ReverseRequest(request) => println!("[reverse request] {request:?}"),
    }
    Ok(())
  }

  /// Wait for the response to the request with the given sequence number. Events that
  /// arrive in the meantime stay buffered for [`Client::next_event`].
  fn wait_for_response(&mut self, request_seq: i64) -> DynResult<Response> {
    loop {
      if let Some(index) = self
        .responses
        .iter()
        .position(|response| response.request_seq == request_seq)
      {
        let response = self.responses.remove(index);
        if !response.success {
          // A failed request carries its reason in `error` (the specification's
          // `body.error`) and/or in the short `message`.
          let command = response.command.as_deref().unwrap_or("request");
          let reason = match (&response.error, &response.message) {
            (Some(error), _) => error.format.clone(),
            (None, Some(message)) => format!("{message:?}"),
            (None, None) => "no reason given".to_string(),
          };
          return Err(format!("{command} (seq {request_seq}) failed: {reason}").into());
        }
        return Ok(response);
      }
      self.pump()?;
    }
  }

  /// Wait for the next event.
  fn next_event(&mut self) -> DynResult<Event> {
    loop {
      if let Some(event) = self.events.pop_front() {
        return Ok(event);
      }
      self.pump()?;
    }
  }
}

/// Print events that arrive while we are waiting for a specific one.
fn log_event(event: Event) {
  match event {
    Event::Output(body) => print!("[debuggee] {}", body.output),
    event => println!("[event] {event:?}"),
  }
}

fn main() -> DynResult<()> {
  let args: Vec<String> = std::env::args().collect();
  let (mode, target, source, line) = match args.as_slice() {
    [_, mode, target, source, line] => (mode.as_str(), target, source, line.parse::<u64>()?),
    _ => {
      eprintln!("usage: lldb-dap-client <launch|attach> <program|pid> <source-file> <line>");
      std::process::exit(2);
    }
  };
  let source = std::fs::canonicalize(source)?;

  let adapter = std::env::var("LLDB_DAP").unwrap_or_else(|_| "lldb-dap".to_string());
  let mut client = Client::spawn(&adapter)?;

  // 1. Negotiate capabilities.
  let seq = client.send(Command::Initialize(requests::InitializeRequestArguments {
    adapter_id: "lldb-dap".to_string(),
    client_name: Some("dap-rs example client".to_string()),
    lines_start_at1: Some(true),
    columns_start_at1: Some(true),
    // Optional per the specification, but lldb-dap 21 rejects the request without it
    // (llvm/llvm-project#170171).
    path_format: Some(requests::InitializeRequestArgumentsPathFormat::Path),
    ..Default::default()
  }))?;
  client.wait_for_response(seq)?;

  // 2. Launch the program (or attach to the running process). The fields beyond the
  //    specification's own (`program`, `pid`, ...) are adapter-specific, which is what
  //    `additional_data` is for.
  let launch_or_attach = match mode {
    "launch" => {
      let program = std::fs::canonicalize(target)?;
      println!("launching {}", program.display());
      client.send(Command::Launch(requests::LaunchRequestArguments {
        additional_data: Some(json!({ "program": program })),
        ..Default::default()
      }))?
    }
    "attach" => {
      let pid: u32 = target.parse()?;
      println!("attaching to pid {pid}");
      client.send(Command::Attach(requests::AttachRequestArguments {
        additional_data: Some(json!({ "pid": pid })),
        ..Default::default()
      }))?
    }
    other => return Err(format!("unknown mode {other:?}, expected launch or attach").into()),
  };

  // 3. The adapter answers `launch`/`attach` only after configuration is done. It signals
  //    with the `initialized` event that it is ready to receive breakpoints.
  loop {
    match client.next_event()? {
      Event::Initialized => break,
      event => log_event(event),
    }
  }
  let seq = client.send(Command::SetBreakpoints(requests::SetBreakpointsArguments {
    source: types::Source {
      path: Some(source.to_string_lossy().into_owned()),
      ..Default::default()
    },
    breakpoints: Some(vec![types::SourceBreakpoint {
      line,
      ..Default::default()
    }]),
    ..Default::default()
  }))?;
  client.wait_for_response(seq)?;
  println!("breakpoint set at {}:{line}", source.display());

  let seq = client.send(Command::ConfigurationDone(None))?;
  client.wait_for_response(seq)?;
  client.wait_for_response(launch_or_attach)?;

  // 4. Run until the breakpoint has been hit three times. On every hit, print the stack
  //    trace and resume the program.
  let mut hits = 0;
  while hits < 3 {
    let stopped = loop {
      match client.next_event()? {
        Event::Stopped(body) => break body,
        Event::Terminated(_) | Event::Exited(_) => {
          println!("debuggee ended before the breakpoint was hit three times");
          return Ok(());
        }
        event => log_event(event),
      }
    };
    hits += 1;

    let thread_id = stopped.thread_id.unwrap_or(1);
    println!("\nstopped (reason: {:?}), stack trace:", stopped.reason);
    let seq = client.send(Command::StackTrace(requests::StackTraceArguments {
      thread_id,
      levels: Some(5),
      ..Default::default()
    }))?;
    if let Some(ResponseBody::StackTrace(trace)) = client.wait_for_response(seq)?.body {
      for frame in &trace.stack_frames {
        let source = frame
          .source
          .as_ref()
          .and_then(|source| source.name.as_deref())
          .unwrap_or("<unknown>");
        println!(
          "  #{:<2} {} ({source}:{})",
          frame.id, frame.name, frame.line
        );
      }
    }

    let seq = client.send(Command::Continue(requests::ContinueArguments {
      thread_id,
      ..Default::default()
    }))?;
    client.wait_for_response(seq)?;
  }

  // 5. Disconnect: kill a launched debuggee, leave an attached one running.
  println!("\ndisconnecting");
  let seq = client.send(Command::Disconnect(Some(requests::DisconnectArguments {
    terminate_debuggee: Some(mode == "launch"),
    ..Default::default()
  })))?;
  client.wait_for_response(seq)?;
  client.adapter.wait()?;
  Ok(())
}
