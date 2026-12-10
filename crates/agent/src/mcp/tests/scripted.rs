//! The server side of the tests: an MCP server that does what a script in an
//! environment variable tells it to.
//!
//! The script is a JSON object. Besides `dir`, where the server keeps its
//! records, every key is optional:
//!
//! - `tools`: what `tools/list` answers; `page` splits it into pages of that
//!   size, `stuck_cursor` makes every page point at the same next one,
//!   `endless_listing` gives every page a cursor never seen before,
//!   `generated_tools` lists that many tools made up on the spot,
//!   `refuse_listing` is a JSON-RPC error to answer with instead.
//! - `revision`, `capabilities`: what `initialize` answers (by default the
//!   client's own revision and the tools capability). `only_revision` turns
//!   down every other revision the way the protocol's own example does, and
//!   `refuse_initialize` is a JSON-RPC error to answer with instead.
//! - `calls`: for a tool name, the steps to take when it is called. A tool
//!   without steps answers with its arguments.
//! - `preamble`, `stderr`: lines printed before anything is read.
//! - `flood_at_start`: print that many bytes on one line before anything.
//! - `noise`: print a line and a notification in front of every answer.
//! - `silent`: read, and never answer; `silent_on_start` does so on the
//!   start of that number only.
//! - `linger`: keep running after the input ended.
//! - `gate`: hold a lock on `gate` until a step opens it.
//! - `announce`, `wait_for`: create a file at start; wait for one to exist.
//! - `exit_on_start`: `{start, code}`, exit at once on that start.
//! - `bystander`: be no server at all, but a process that holds the streams
//!   it was started with, and a lock on `bystander`, until it is killed.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_exec::Program;
use serde_json::{Value, json};

/// The variable that turns the test binary into a server.
pub(super) const SCRIPT: &str = "GPTERMINAL_TEST_MCP_SERVER";

pub(super) fn open_lock(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .expect("open lock file")
}

fn append(path: &Path, line: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open record");
    writeln!(file, "{line}").expect("write record");
}

fn hang() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// Prints `bytes` bytes without ending the line. The client stops reading
/// somewhere on the way, which this takes for the end of the matter.
fn flood(bytes: u64) {
    let chunk = [b'x'; 64 * 1024];
    let mut out = std::io::stdout().lock();
    let mut left = bytes as usize;
    while left > 0 {
        let now = left.min(chunk.len());
        if out
            .write_all(&chunk[..now])
            .and_then(|()| out.flush())
            .is_err()
        {
            return;
        }
        left -= now;
    }
}

struct Server {
    script: Value,
    dir: PathBuf,
    /// Which start of this server the process is, counted from one.
    start: u64,
    gate: Option<File>,
    held: Vec<(Value, Value)>,
    last_answer: Value,
    input: std::io::Lines<std::io::StdinLock<'static>>,
}

/// Runs the server until its input ends. Never returns.
pub(super) fn serve(script: &str) -> ! {
    let script: Value = serde_json::from_str(script).expect("the script is JSON");
    let dir = PathBuf::from(
        script["dir"]
            .as_str()
            .expect("the script names a directory"),
    );
    if script["bystander"] == true {
        let held = open_lock(&dir.join("bystander"));
        held.lock().expect("lock bystander");
        File::create(dir.join("bystander-up")).expect("announce the bystander");
        hang();
    }
    append(&dir.join("starts"), "start");
    let start = std::fs::read_to_string(dir.join("starts"))
        .expect("read starts")
        .lines()
        .count() as u64;
    let alive = open_lock(&dir.join("alive"));
    alive.lock().expect("lock alive");

    let mut server = Server {
        gate: script["gate"].as_bool().unwrap_or(false).then(|| {
            let gate = open_lock(&dir.join("gate"));
            gate.lock().expect("lock gate");
            gate
        }),
        script,
        dir,
        start,
        held: Vec::new(),
        last_answer: Value::Null,
        input: std::io::stdin().lines(),
    };
    server.run();
    File::create(server.dir.join("saw-end-of-input")).expect("mark the end of input");
    if server.script["linger"] == true {
        hang();
    }
    std::process::exit(0);
}

impl Server {
    fn run(&mut self) {
        if let Some(path) = self.script["announce"].as_str() {
            File::create(path).expect("announce");
        }
        if let Some(path) = self.script["wait_for"].as_str() {
            while !Path::new(path).exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        for line in self.lines("stderr") {
            eprintln!("{line}");
        }
        for line in self.lines("preamble") {
            println!("{line}");
        }
        if let Some(bytes) = self.script["flood_at_start"].as_u64() {
            flood(bytes);
        }
        let exit = &self.script["exit_on_start"];
        if exit["start"].as_u64() == Some(self.start) {
            std::process::exit(exit["code"].as_i64().expect("an exit code") as i32);
        }
        while let Some(message) = self.read() {
            self.handle(&message);
        }
    }

    fn lines(&self, key: &str) -> Vec<String> {
        let lines = self.script[key].as_array().cloned().unwrap_or_default();
        lines
            .iter()
            .map(|line| line.as_str().expect("a line of text").to_owned())
            .collect()
    }

    /// The next message from the client, recorded before it is acted on.
    fn read(&mut self) -> Option<Value> {
        let line = self.input.next()?.expect("read stdin");
        append(&self.dir.join("received"), &line);
        Some(serde_json::from_str(&line).expect("the client sends JSON"))
    }

    fn send(&self, message: &Value) {
        println!("{message}");
    }

    fn answer(&self, id: &Value, result: Value) {
        if self.script["noise"] == true {
            println!("about to answer");
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {"level": "info", "data": "working"},
            }));
        }
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn answer_text(&self, id: &Value, text: &str) {
        self.answer(id, json!({"content": [{"type": "text", "text": text}]}));
    }

    fn refuse(&self, id: &Value, error: &Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
    }

    fn handle(&mut self, message: &Value) {
        if self.script["silent"] == true
            || self.script["silent_on_start"].as_u64() == Some(self.start)
        {
            return;
        }
        let id = &message["id"];
        match message["method"].as_str() {
            Some("initialize") => {
                let asked = &message["params"]["protocolVersion"];
                if let refusal @ Value::Object(_) = &self.script["refuse_initialize"] {
                    return self.refuse(id, refusal);
                }
                let only = &self.script["only_revision"];
                if !only.is_null() && only != asked {
                    return self.refuse(
                        id,
                        &json!({
                            "code": -32602,
                            "message": "Unsupported protocol version",
                            "data": {"supported": [only], "requested": asked},
                        }),
                    );
                }
                let revision = match &self.script["revision"] {
                    Value::Null => asked.clone(),
                    revision => revision.clone(),
                };
                let capabilities = match &self.script["capabilities"] {
                    Value::Null => json!({"tools": {}}),
                    capabilities => capabilities.clone(),
                };
                self.answer(
                    id,
                    json!({
                        "protocolVersion": revision,
                        "capabilities": capabilities,
                        "serverInfo": {"name": "scripted", "version": "1"},
                    }),
                );
            }
            Some("tools/list") => self.list(id, &message["params"]["cursor"]),
            Some("tools/call") => {
                let params = &message["params"];
                let name = params["name"].as_str().expect("a tool name");
                let steps = match &self.script["calls"][name] {
                    Value::Array(steps) => steps.clone(),
                    _ => vec![json!({"echo": true})],
                };
                self.call(id, &params["arguments"], &steps);
            }
            // Notifications, and answers nobody is waiting for.
            _ => {}
        }
    }

    fn list(&self, id: &Value, cursor: &Value) {
        if let refusal @ Value::Object(_) = &self.script["refuse_listing"] {
            return self.refuse(id, refusal);
        }
        let mut tools = self.script["tools"].as_array().cloned().unwrap_or_default();
        let generated = self.script["generated_tools"].as_u64().unwrap_or(0);
        tools.extend((0..generated).map(|n| json!({"name": format!("tool-{n}")})));
        if self.script["stuck_cursor"] == true {
            return self.answer(id, json!({"tools": tools, "nextCursor": "again"}));
        }
        if self.script["endless_listing"] == true {
            let page = cursor
                .as_str()
                .map_or(0, |c| c.parse::<u64>().expect("a cursor"));
            let next = (page + 1).to_string();
            return self.answer(id, json!({"tools": tools, "nextCursor": next}));
        }
        let Some(size) = self.script["page"].as_u64() else {
            return self.answer(id, json!({"tools": tools}));
        };
        let from: usize = cursor.as_str().map_or(0, |c| c.parse().expect("a cursor"));
        let to = (from + size as usize).min(tools.len());
        let mut page = json!({"tools": tools[from..to]});
        if to < tools.len() {
            page["nextCursor"] = json!(to.to_string());
        }
        self.answer(id, page);
    }

    /// Starts a process that inherits this server's streams and outlives it,
    /// the way the real server behind a launcher does, and returns once that
    /// process runs.
    fn leave_bystander(&self) {
        let script = json!({"dir": self.dir, "bystander": true});
        let program = Program::new(std::env::current_exe().expect("path of the test binary"))
            .args(["--exact", "mcp::tests::scripted_server", "--nocapture"])
            .env(SCRIPT, script.to_string());
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the bystander");
            // It never ends by itself; this server exits first.
            let _ = runtime.block_on(program.status());
        });
        while !self.dir.join("bystander-up").exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn call(&mut self, id: &Value, arguments: &Value, steps: &[Value]) {
        for step in steps {
            if step["on_start"]
                .as_u64()
                .is_some_and(|only| only != self.start)
            {
                continue;
            }
            if step["echo"] == true {
                self.answer_text(id, &arguments.to_string());
            } else if let Some(text) = step["text"].as_str() {
                self.answer_text(id, text);
            } else if let Some(result) = step.get("answer").filter(|result| result.is_object()) {
                self.answer(id, result.clone());
            } else if let Some(error) = step.get("error") {
                self.refuse(id, error);
            } else if let Some(size) = step["fill"].as_u64() {
                self.answer_text(id, &"é".repeat(size as usize));
            } else if let Some(bytes) = step["flood"].as_u64() {
                flood(bytes);
            } else if let Some(count) = step["values"].as_u64() {
                let values = vec![0; count as usize];
                self.answer(id, json!({"content": [], "structuredContent": values}));
            } else if step["leave_behind"] == true {
                self.leave_bystander();
            } else if let Some(variable) = step["env"].as_str() {
                self.answer_text(id, &std::env::var(variable).unwrap_or_default());
            } else if let Some(code) = step["exit"].as_i64() {
                std::process::exit(code as i32);
            } else if let Some(method) = step["request"].as_str() {
                self.send(&json!({"jsonrpc": "2.0", "id": "srv-1", "method": method}));
                self.last_answer = loop {
                    let message = self.read().expect("the client answers");
                    if message["id"] == "srv-1" {
                        break message;
                    }
                };
            } else if step["answer_last"] == true {
                self.answer_text(id, &self.last_answer.to_string());
            } else if step["hold"] == true {
                self.held.push((id.clone(), arguments.clone()));
            } else if step["release"] == true {
                for (id, arguments) in std::mem::take(&mut self.held) {
                    self.answer_text(&id, &arguments.to_string());
                }
            } else if step["open_gate"] == true {
                self.gate = None;
            } else if step["hang"] == true {
                return;
            } else {
                panic!("the script has a step this server does not know: {step}");
            }
        }
    }
}
