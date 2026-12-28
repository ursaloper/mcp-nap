//! Answers the client from saved lists and wakes the server for everything else.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Error, ErrorKind, Write, stdin, stdout};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::lines::{Line, LineReader};
use crate::server::{STOP_TIMEOUT, Server, ServerOutput};

const START_TIMEOUT: Duration = Duration::from_secs(60);
// Claude Code sends SIGINT, then SIGTERM, and kills the proxy about half a second later.
const QUIT_TIMEOUT: Duration = Duration::from_millis(300);

/// The lists a server has when it declares the capability.
const LISTS: [(&str, &str); 4] = [
    ("tools", "tools/list"),
    ("prompts", "prompts/list"),
    ("resources", "resources/list"),
    ("resources", "resources/templates/list"),
];

#[derive(Deserialize)]
struct Envelope {
    id: Option<Value>,
    method: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

#[derive(Serialize)]
struct Reply<'a> {
    jsonrpc: &'a str,
    id: &'a Value,
    #[serde(flatten)]
    answer: &'a Answer,
}

type Answers = BTreeMap<String, Answer>;

struct State {
    server: Option<Arc<Server>>,
    open_requests: HashSet<Value>,
    last_work_at: Instant,
}

/// A session starts on saved answers, the server is not running yet.
///
/// The first real request starts the server, saves its fresh lists and then goes to it.
/// From then on a thread passes its answers to the client, the main loop passes requests to it.
/// A server that had nothing to do for `idle` is stopped, the next request starts it again.
pub struct Proxy {
    command: Vec<String>,
    idle: Option<Duration>,
    cache_dir: PathBuf,
    signals: RawFd,
    client: LineReader,
    waiting_lines: VecDeque<Vec<u8>>,
    hello: Value,
    answers: Answers,
    state: Arc<Mutex<State>>,
}

impl Proxy {
    /// A zero `idle` means that the server is never stopped.
    pub fn new(command: Vec<String>, idle: Duration, cache_dir: PathBuf) -> Self {
        let signals = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            libc::signalfd(-1, &set, libc::SFD_CLOEXEC)
        };
        let state =
            State { server: None, open_requests: HashSet::new(), last_work_at: Instant::now() };
        Self {
            command,
            idle: Some(idle).filter(|idle| !idle.is_zero()),
            cache_dir,
            signals,
            client: LineReader::new(stdin().as_raw_fd()),
            waiting_lines: VecDeque::new(),
            hello: Value::Null,
            answers: Answers::new(),
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub fn run(mut self) -> i32 {
        let exit_code = loop {
            if let Some(line) = self.waiting_lines.pop_front() {
                self.handle(&line);
                continue;
            }
            match self.client.read(self.time_to_sleep(), &[self.signals]) {
                Ok(Line::Text(line)) => self.handle(&line),
                Ok(Line::TimedOut) => self.stop_idle_server(),
                Ok(Line::Other(_)) => break 128 + self.take_signal(),
                Ok(Line::Closed) => break 0,
                Err(error) => {
                    eprintln!("mcp-nap: cannot read from the client: {error}");
                    break 1;
                }
            }
        };
        let server = self.state.lock().unwrap().server.take();
        if let Some(server) = server {
            server.stop(QUIT_TIMEOUT);
        }
        exit_code
    }

    fn take_signal(&self) -> i32 {
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        unsafe { libc::read(self.signals, (&raw mut info).cast(), size_of_val(&info)) };
        info.ssi_signo as i32
    }

    /// How long the server may still wait for work, None when it does not have to stop.
    fn time_to_sleep(&self) -> Option<Duration> {
        let idle = self.idle?;
        let state = self.state.lock().unwrap();
        state.server.as_ref()?;
        if state.open_requests.is_empty() {
            return Some(idle.saturating_sub(state.last_work_at.elapsed()));
        }
        Some(idle)
    }

    fn handle(&mut self, line: &[u8]) {
        let message: Envelope = match serde_json::from_slice(line) {
            Ok(message) => message,
            Err(error) => {
                eprintln!("mcp-nap: a broken message from the client: {error}");
                return;
            }
        };
        let method = message.method.as_deref();
        if let (Some("initialize"), Some(id)) = (method, &message.id) {
            self.greet(id, line);
            return;
        }
        // Passed on, regular pings would keep the server awake forever.
        if let (Some("ping"), Some(id)) = (method, &message.id) {
            send_answer(id, &Answer { result: Some(json!({})), error: None });
            return;
        }
        if let (true, Some(id)) = (self.hello.is_null(), &message.id) {
            // Claude Code asks for a newer protocol first, a refusal makes it send the greeting.
            let refusal = json!({"code": -32601, "message": "Method not found"});
            send_answer(id, &Answer { result: None, error: Some(refusal) });
            return;
        }

        let awake_server = self.state.lock().unwrap().server.clone();
        let server = match awake_server {
            Some(server) => server,
            None => {
                // Notifications and late answers have no one to read them.
                let (Some(method), Some(id)) = (method, &message.id) else { return };
                if let Some(answer) = self.answers.get(method) {
                    send_answer(id, answer);
                    return;
                }
                match self.start_server() {
                    Ok(server) => server,
                    Err(reason) => {
                        send_answer(id, &failure(&reason));
                        return;
                    }
                }
            }
        };

        match (method, message.id) {
            (Some("notifications/cancelled"), _) => {
                let cancelled: Value = serde_json::from_slice(line).unwrap_or_default();
                let mut state = self.state.lock().unwrap();
                state.open_requests.remove(&cancelled["params"]["requestId"]);
                state.last_work_at = Instant::now();
            }
            (Some(_), Some(id)) => {
                let mut state = self.state.lock().unwrap();
                if state.server.is_none() {
                    drop(state);
                    // It died a moment ago, its open requests are already reported.
                    send_answer(&id, &failure("mcp-nap: the server has just stopped"));
                    return;
                }
                state.open_requests.insert(id);
            }
            _ => {}
        }
        match server.send(line, None) {
            // Its death makes the answer thread report the open requests.
            Err(error) if error.kind() != ErrorKind::Interrupted => server.stop(STOP_TIMEOUT),
            _ => {}
        }
    }

    fn greet(&mut self, id: &Value, line: &[u8]) {
        let message: Value = serde_json::from_slice(line).unwrap_or_default();
        self.hello = message["params"].clone();
        let saved = fs::read(self.cache_file()).ok();
        let saved = saved.and_then(|text| serde_json::from_slice::<Answers>(&text).ok());
        if let Some(answers) = saved.filter(|answers| answers.contains_key("initialize")) {
            self.answers = answers;
            send_answer(id, &self.answers["initialize"]);
            return;
        }
        match self.start_server() {
            Ok(server) => {
                send_answer(id, &self.answers["initialize"]);
                self.state.lock().unwrap().server = None;
                server.stop(STOP_TIMEOUT);
            }
            Err(reason) => send_answer(id, &failure(&reason)),
        }
    }

    fn cache_file(&self) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        self.command.hash(&mut hasher);
        // A server may answer differently to another protocol version.
        self.hello["protocolVersion"].to_string().hash(&mut hasher);
        // "node server.js" is another server in another folder.
        let has_local_file =
            |part: &String| Path::new(part).is_relative() && Path::new(part).exists();
        if self.command.iter().any(has_local_file) {
            env::current_dir().ok().hash(&mut hasher);
        }
        self.cache_dir.join(format!("{:016x}.json", hasher.finish()))
    }

    fn start_server(&mut self) -> Result<Arc<Server>, String> {
        // The arguments may hold a password, the client must not see them.
        let name = self.command[0].clone();
        let (server, mut output) = Server::start(&self.command, self.signals)
            .map_err(|error| format!("mcp-nap: cannot start {name}: {error}"))?;
        let answers = match self.learn(&server, &mut output.reader) {
            Ok(answers) => answers,
            Err(reason) => {
                server.stop(QUIT_TIMEOUT);
                return Err(format!("mcp-nap: {name} {reason}"));
            }
        };
        self.answers = answers;
        self.save();
        let mut state = self.state.lock().unwrap();
        state.server = Some(Arc::clone(&server));
        state.last_work_at = Instant::now();
        drop(state);
        let awake_server = Arc::clone(&server);
        let state = Arc::clone(&self.state);
        thread::spawn(move || pass_answers(&name, &awake_server, output, &state));
        Ok(server)
    }

    fn learn(&mut self, server: &Server, reader: &mut LineReader) -> Result<Answers, String> {
        let deadline = Instant::now() + START_TIMEOUT;
        let hello = self.hello.clone();
        let greeting = self.ask(server, reader, deadline, "initialize", &hello)?;
        let Some(result) = &greeting.result else {
            // The text of the error may repeat a password from the command.
            let code = json!(greeting.error.unwrap_or_default()["code"].as_i64());
            return Err(format!("refused to start, code {code}, connect it directly to see why"));
        };
        let capabilities = result["capabilities"].clone();
        let ready = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
        server.send(ready, Some(deadline)).map_err(start_failure)?;

        let mut answers = Answers::from([("initialize".to_owned(), greeting)]);
        for (capability, method) in LISTS {
            if capabilities.get(capability).is_none() {
                continue;
            }
            let mut answer = self.ask(server, reader, deadline, method, &json!({}))?;
            let mut seen_cursors = HashSet::new();
            while let Some(cursor) = take_cursor(&mut answer) {
                let params = json!({ "cursor": cursor });
                if !seen_cursors.insert(cursor) {
                    return Err(format!("repeats a page of {method}"));
                }
                let next = self.ask(server, reader, deadline, method, &params)?;
                if next.result.is_none() {
                    // A part of the list must not pass for the whole one.
                    answer = next;
                    break;
                }
                add_page(&mut answer, next);
            }
            answers.insert(method.to_owned(), answer);
        }
        Ok(answers)
    }

    fn ask(
        &mut self,
        server: &Server,
        reader: &mut LineReader,
        deadline: Instant,
        method: &str,
        params: &Value,
    ) -> Result<Answer, String> {
        let id = json!(format!("mcp-nap:{method}"));
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let request = format!("{request}\n");
        server.send(request.as_bytes(), Some(deadline)).map_err(start_failure)?;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            // A server that writes without a pause never lets the read time out.
            if left.is_zero() {
                return Err("did not answer at start".to_owned());
            }
            let line = match reader.read(Some(left), &[self.signals, stdin().as_raw_fd()]) {
                Ok(Line::Text(line)) => line,
                Ok(Line::TimedOut) => return Err("did not answer at start".to_owned()),
                // The signal stays unread, the main loop quits on it.
                Ok(Line::Other(fd)) if fd == self.signals => {
                    return Err("was stopped at start".to_owned());
                }
                Ok(Line::Other(_)) => {
                    self.hear_client(server, deadline)?;
                    continue;
                }
                _ => return Err("exited at start".to_owned()),
            };
            // Some servers print logs to stdout.
            let Ok(message) = serde_json::from_slice::<Envelope>(&line) else { continue };
            if message.method.is_none() && message.id.as_ref() == Some(&id) {
                return serde_json::from_slice(&line).map_err(|error| error.to_string());
            }
            if !self.answers.is_empty() {
                send(&line);
            } else if let (Some(_), Some(id)) = (message.method, message.id) {
                // Before the first greeting the client does not expect messages.
                let refusal = reply(&id, &failure("mcp-nap: the client is not ready"));
                server.send(refusal.as_bytes(), Some(deadline)).map_err(start_failure)?;
            }
        }
    }

    /// The server may need an answer of the client before it gives its lists.
    fn hear_client(&mut self, server: &Server, deadline: Instant) -> Result<(), String> {
        while Instant::now() < deadline {
            match self.client.read(Some(Duration::ZERO), &[self.signals]) {
                Ok(Line::Text(line)) => match serde_json::from_slice(&line) {
                    Ok(Envelope { id: Some(_), method: None }) => {
                        server.send(&line, Some(deadline)).map_err(start_failure)?;
                    }
                    _ => self.waiting_lines.push_back(line),
                },
                Ok(Line::TimedOut | Line::Other(_)) => break,
                _ => return Err("lost the client at start".to_owned()),
            }
        }
        Ok(())
    }

    fn save(&self) {
        let cache_file = self.cache_file();
        let tools = self.answers.get("tools/list").and_then(|answer| answer.result.as_ref());
        if tools.and_then(|tools| tools["tools"].as_array()).is_none_or(Vec::is_empty) {
            // A saved empty list would hide the server from the client in every next session.
            let _ = fs::remove_file(cache_file);
            return;
        }
        let draft = cache_file.with_extension(process::id().to_string());
        let text = json!(self.answers).to_string();
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let saved = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.cache_dir)
            .and_then(|()| options.open(&draft))
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .and_then(|()| fs::rename(&draft, &cache_file));
        if let Err(error) = saved {
            eprintln!("mcp-nap: cannot save {}: {error}", cache_file.display());
        }
    }

    fn stop_idle_server(&self) {
        let mut state = self.state.lock().unwrap();
        let is_idle = self.idle.is_some_and(|idle| state.last_work_at.elapsed() >= idle);
        if !is_idle || !state.open_requests.is_empty() {
            return;
        }
        let server = state.server.take();
        drop(state);
        if let Some(server) = server {
            server.stop(STOP_TIMEOUT);
        }
    }
}

fn pass_answers(name: &str, server: &Arc<Server>, mut output: ServerOutput, state: &Mutex<State>) {
    while let Ok(Line::Text(line)) = output.reader.read(None, &[]) {
        let Ok(message) = serde_json::from_slice::<Envelope>(&line) else { continue };
        if let (None, Some(id)) = (&message.method, message.id) {
            let mut state = state.lock().unwrap();
            if state.open_requests.remove(&id) {
                state.last_work_at = Instant::now();
            }
        }
        send(&line);
    }
    let status = output.exit.join().ok().flatten();
    let mut state = state.lock().unwrap();
    if !state.server.as_ref().is_some_and(|current| Arc::ptr_eq(current, server)) {
        return;
    }
    state.server = None;
    let lost_requests = std::mem::take(&mut state.open_requests);
    drop(state);
    let reason = match status {
        Some(status) => format!("mcp-nap: {name} stopped, {status}"),
        None => format!("mcp-nap: {name} stopped"),
    };
    for id in lost_requests {
        send_answer(&id, &failure(&reason));
    }
}

fn take_cursor(answer: &mut Answer) -> Option<Value> {
    answer.result.as_mut()?.as_object_mut()?.remove("nextCursor").filter(Value::is_string)
}

fn add_page(answer: &mut Answer, next: Answer) {
    let (Some(Value::Object(all)), Some(Value::Object(page))) = (&mut answer.result, next.result)
    else {
        return;
    };
    for (key, value) in page {
        match (all.get_mut(&key), value) {
            (Some(Value::Array(items)), Value::Array(more)) => items.extend(more),
            (_, value) => {
                all.insert(key, value);
            }
        }
    }
}

fn start_failure(error: Error) -> String {
    let reason = match error.kind() {
        ErrorKind::Interrupted => "was stopped at start",
        ErrorKind::TimedOut => "did not answer at start",
        _ => "exited at start",
    };
    reason.to_owned()
}

fn failure(reason: &str) -> Answer {
    Answer { result: None, error: Some(json!({"code": -32000, "message": reason})) }
}

fn reply(id: &Value, answer: &Answer) -> String {
    format!("{}\n", json!(Reply { jsonrpc: "2.0", id, answer }))
}

fn send_answer(id: &Value, answer: &Answer) {
    send(reply(id, answer).as_bytes());
}

fn send(line: &[u8]) {
    let mut output = stdout().lock();
    // A failed write means the client is gone, the main loop sees that itself.
    let _ = output.write_all(line).and_then(|()| output.flush());
}
