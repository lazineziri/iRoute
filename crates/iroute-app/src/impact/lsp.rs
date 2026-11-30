use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use iroute_core::{Approval, Config, Profile, Sandbox};
use serde_json::{Value, json};
use tempfile::TempDir;
use url::Url;

use crate::{execution::RunError, execution_files::digest};

use super::{
    graph::{Graph, NodeId},
    syntax::{Language, Relation, SourceRange},
};

const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_SEMANTIC_LINKS: usize = 500;
const SERVER_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) struct Snapshot {
    server: PathBuf,
    _directory: TempDir,
    root: PathBuf,
}

impl Snapshot {
    pub fn new(server: &Path, config: &Config) -> Result<Self, RunError> {
        if config.execution.profile == Profile::LocalOnly
            || config.security.approval != Approval::OnRequest
            || config.security.sandbox == Sandbox::ReadOnly
        {
            return Err(RunError::denied(
                "The effective policy does not allow a standalone language server. Use the syntax analysis.",
            ));
        }
        if !server.is_absolute() {
            return Err(RunError::invalid(
                "invalid_language_server",
                "Specify an absolute path to a trusted language server.",
            ));
        }
        if !server.canonicalize().is_ok_and(|path| path.is_file()) {
            return Err(RunError::invalid(
                "invalid_language_server",
                "The language-server executable is unavailable.",
            ));
        }
        let directory = tempfile::tempdir()
            .map_err(|_| RunError::io("Could not create the language-server snapshot."))?;
        let root = directory
            .path()
            .canonicalize()
            .map_err(|_| RunError::io("Could not open the language-server snapshot."))?;
        Ok(Self {
            server: server.to_owned(),
            _directory: directory,
            root,
        })
    }

    pub fn copy(&self, path: &str, text: &str) -> Result<(), RunError> {
        let file = self.root.join(path);
        let parent = file
            .parent()
            .ok_or_else(|| RunError::io("Invalid language-server snapshot path."))?;
        fs::create_dir_all(parent)
            .and_then(|()| fs::write(file, text))
            .map_err(|_| RunError::io("Could not populate the language-server snapshot."))
    }

    pub fn enrich(&self, graph: &mut Graph<'_>, target: NodeId) -> &'static str {
        let file = &graph.files[target.file];
        let Some(symbol) = target.symbol else {
            return "Select a symbol or path:line for language-server evidence.";
        };
        let path = self.root.join(&file.path);
        let Some(uri) = Url::from_file_path(&path).ok() else {
            return unavailable();
        };
        let Some(root_uri) = Url::from_directory_path(&self.root).ok() else {
            return unavailable();
        };
        let Some(text) = self.read_snapshot(&file.path, &file.sha256) else {
            return unavailable();
        };
        let declaration = file.parsed.declarations[symbol].at;
        let Some(prefix) = text.get(..declaration.start_byte) else {
            return unavailable();
        };
        let column = prefix
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .encode_utf16()
            .count();
        let params = json!({
            "textDocument": { "uri": uri.as_str() },
            "position": { "line": declaration.start_line - 1, "character": column }
        });
        let mut command = Command::new(&self.server);
        if file.language != Language::Rust {
            command.arg("--stdio");
        }
        let mut path = vec![
            self.server
                .parent()
                .unwrap_or(Path::new("/usr/bin"))
                .to_owned(),
        ];
        path.extend(
            ["/usr/bin", "/bin", "/opt/homebrew/bin", "/usr/local/bin"]
                .into_iter()
                .map(PathBuf::from),
        );
        let Ok(path) = std::env::join_paths(path) else {
            return unavailable();
        };
        let Ok(mut child) = command
            .current_dir(&self.root)
            .process_group(0)
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.root)
            .env("CARGO_NET_OFFLINE", "true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return unavailable();
        };
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let language = file.language.name();
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut client = Client {
                input: BufReader::new(stdout),
                output: stdin,
            };
            let result = client.query(root_uri.as_str(), uri.as_str(), language, &text, params);
            let _ = result_tx.send(result);
        });
        let replies = result_rx.recv_timeout(SERVER_TIMEOUT);
        if let Some(group) = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        } else {
            let _ = child.kill();
        }
        let _ = child.wait();
        let Ok(Ok(replies)) = replies else {
            return unavailable();
        };
        let mut admitted = 0;
        let mut documents = BTreeMap::new();
        let deadline = Instant::now() + SERVER_TIMEOUT;
        for reply in replies {
            let items = reply
                .locations
                .as_array()
                .map_or(std::slice::from_ref(&reply.locations), Vec::as_slice);
            for item in items.iter().take(MAX_SEMANTIC_LINKS) {
                if Instant::now() >= deadline {
                    return "Language-server evidence reached its validation deadline.";
                }
                let uri = item
                    .get("uri")
                    .or_else(|| item.get("targetUri"))
                    .and_then(Value::as_str);
                let range = item
                    .get("range")
                    .or_else(|| item.get("targetSelectionRange"));
                let Some(path) = uri
                    .and_then(|uri| Url::parse(uri).ok())
                    .and_then(|uri| uri.to_file_path().ok())
                    .and_then(|path| {
                        path.strip_prefix(&self.root)
                            .ok()?
                            .to_str()
                            .map(str::to_owned)
                    })
                else {
                    continue;
                };
                let Some(file) = graph.by_path(&path) else {
                    continue;
                };
                let Some(text) = documents
                    .entry(file)
                    .or_insert_with(|| self.read_snapshot(&path, &graph.files[file].sha256))
                else {
                    continue;
                };
                let Some(range) = range.and_then(|range| source_range(text, range)) else {
                    continue;
                };
                if graph.add_semantic(target, reply.relation, reply.definition, file, range) {
                    admitted += 1;
                    if admitted == MAX_SEMANTIC_LINKS {
                        return "Language-server evidence reached its output limit.";
                    }
                }
            }
        }
        if admitted == 0 {
            "The language server returned no in-scope links for this target."
        } else {
            "Language-server links were checked against the indexed source snapshot."
        }
    }

    fn read_snapshot(&self, path: &str, expected: &str) -> Option<String> {
        let file = self.root.join(path);
        let meta = fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > MAX_FRAME_BYTES as u64 {
            return None;
        }
        let resolved = file.canonicalize().ok()?;
        if !resolved.starts_with(&self.root) {
            return None;
        }
        let mut text = String::new();
        fs::File::open(resolved)
            .ok()?
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_to_string(&mut text)
            .ok()?;
        (digest(text.as_bytes()) == expected).then_some(text)
    }
}

fn unavailable() -> &'static str {
    "Language-server evidence was unavailable. The report uses syntax evidence."
}

struct Client<R, W> {
    input: R,
    output: W,
}

struct Reply {
    relation: Relation,
    definition: bool,
    locations: Value,
}

impl<R: BufRead, W: Write> Client<R, W> {
    fn query(
        &mut self,
        root: &str,
        uri: &str,
        language: &str,
        text: &str,
        params: Value,
    ) -> io::Result<Vec<Reply>> {
        let initialized = self.request(1, "initialize", json!({
            "processId": std::process::id(), "rootUri": root,
            "workspaceFolders": [{"uri": root, "name": "iRoute snapshot"}],
            "capabilities": {
                "general": {"positionEncodings": ["utf-16"]},
                "textDocument": {"definition": {"linkSupport": true}, "implementation": {"linkSupport": true}}
            },
            "initializationOptions": {
                "cargo": {"buildScripts": {"enable": false}}, "procMacro": {"enable": false},
                "checkOnSave": false, "disableAutomaticTypingAcquisition": true
            }
        }))?;
        let capabilities = &initialized["capabilities"];
        if capabilities["positionEncoding"]
            .as_str()
            .is_some_and(|encoding| encoding != "utf-16")
        {
            return Err(io::Error::other("Unsupported position encoding"));
        }
        self.send(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}))?;
        self.send(
            json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
                "textDocument": {"uri": uri, "languageId": language, "version": 1, "text": text}
            }}),
        )?;
        let mut replies = Vec::new();
        for (id, (method, capability, relation)) in [
            (
                "textDocument/definition",
                "definitionProvider",
                Relation::References,
            ),
            (
                "textDocument/references",
                "referencesProvider",
                Relation::References,
            ),
            (
                "textDocument/implementation",
                "implementationProvider",
                Relation::Implements,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if capabilities[capability].is_null() || capabilities[capability] == false {
                continue;
            }
            let mut params = params.clone();
            if method == "textDocument/references" {
                params["context"] = json!({"includeDeclaration": false});
            }
            if let Ok(result) = self.request(id + 2, method, params) {
                replies.push(Reply {
                    relation,
                    definition: id == 0,
                    locations: result,
                });
            }
        }
        Ok(replies)
    }

    fn request(&mut self, id: usize, method: &str, params: Value) -> io::Result<Value> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        for _ in 0..128 {
            let reply = read_message(&mut self.input)?;
            if reply.get("method").is_some() {
                if let Some(id) = reply.get("id") {
                    self.send(json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32601, "message": "Client method unavailable"
                    }}))?;
                }
            } else if reply["id"].as_u64() == Some(id as u64) {
                return reply
                    .get("result")
                    .cloned()
                    .ok_or_else(|| io::Error::other("Language-server request failed"));
            }
        }
        Err(io::Error::other("Too many language-server messages"))
    }

    fn send(&mut self, message: Value) -> io::Result<()> {
        let bytes = serde_json::to_vec(&message)?;
        write!(self.output, "Content-Length: {}\r\n\r\n", bytes.len())?;
        self.output.write_all(&bytes)?;
        self.output.flush()
    }
}

fn read_message(reader: &mut impl BufRead) -> io::Result<Value> {
    let mut headers = Vec::new();
    let mut length = None;
    loop {
        let count = reader.take(8193).read_until(b'\n', &mut headers)?;
        if count == 0 || headers.len() > 8192 || !headers.ends_with(b"\r\n") {
            return Err(io::Error::other("Invalid language-server header"));
        }
        let line = &headers[headers.len() - count..headers.len() - 2];
        if line.is_empty() {
            break;
        }
        if let Some((field, value)) = std::str::from_utf8(line)
            .ok()
            .and_then(|line| line.split_once(':'))
            && field.eq_ignore_ascii_case("Content-Length")
        {
            if length.is_some() {
                return Err(io::Error::other("Duplicate content length"));
            }
            length = Some(
                value
                    .trim()
                    .parse()
                    .map_err(|_| io::Error::other("Invalid content length"))?,
            );
        }
    }
    let length: usize = length
        .filter(|length| *length <= MAX_FRAME_BYTES)
        .ok_or_else(|| io::Error::other("Invalid language-server body size"))?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn source_range(text: &str, range: &Value) -> Option<SourceRange> {
    let locate = |position: &Value| {
        let line: usize = position["line"].as_u64()?.try_into().ok()?;
        let unit: usize = position["character"].as_u64()?.try_into().ok()?;
        let mut lines = text.split('\n');
        let absolute = lines
            .by_ref()
            .take(line)
            .map(|line| line.len() + 1)
            .sum::<usize>();
        let content = lines.next()?.trim_end_matches('\r');
        let mut count = 0;
        for (byte, c) in content.char_indices() {
            if count == unit {
                return Some((line + 1, byte + 1, absolute + byte));
            }
            count += c.len_utf16();
        }
        (unit == count).then_some((line + 1, content.len() + 1, absolute + content.len()))
    };
    let (start_line, start_column, start_byte) = locate(&range["start"])?;
    let (end_line, end_column, end_byte) = locate(&range["end"])?;
    (end_byte >= start_byte).then_some(SourceRange {
        start_line,
        start_column,
        end_line,
        end_column,
        start_byte,
        end_byte,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(message: Value) -> Vec<u8> {
        let body = serde_json::to_vec(&message).unwrap();
        let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        bytes.extend(body);
        bytes
    }

    #[test]
    fn queries_advertised_capabilities_and_rejects_workspace_edits() {
        let mut messages = frame(json!({"jsonrpc":"2.0", "id":1, "result":{"capabilities":{
            "definitionProvider": true, "referencesProvider": true, "implementationProvider": {}
        }}}));
        messages.extend(frame(
            json!({"jsonrpc":"2.0","id":1000,"method":"workspace/applyEdit","params":{}}),
        ));
        for id in 2..=4 {
            messages.extend(frame(json!({"jsonrpc":"2.0","id":id,"result":[]})));
        }
        let mut client = Client {
            input: Cursor::new(messages),
            output: Vec::new(),
        };
        let replies = client
            .query(
                "file:///snapshot",
                "file:///snapshot/src/lib.rs",
                "rust",
                "fn f() {}",
                json!({}),
            )
            .unwrap();
        assert_eq!(replies.len(), 3);
        assert!(replies[0].definition);
        assert_eq!(replies[2].relation, Relation::Implements);
        let mut sent = Cursor::new(client.output);
        let mut calls = Vec::new();
        while (sent.position() as usize) < sent.get_ref().len() {
            calls.push(read_message(&mut sent).unwrap());
        }
        assert!(
            calls
                .iter()
                .any(|message| message["id"] == 1000 && message["error"]["code"] == -32601)
        );
        assert!(
            calls
                .iter()
                .any(|message| message["method"] == "textDocument/references"
                    && message["params"]["context"]["includeDeclaration"] == false)
        );
        assert!(read_message(&mut Cursor::new(b"Content-Length: 99999999\r\n\r\n")).is_err());
    }

    #[test]
    fn translates_utf16_locations_to_source_byte_ranges() {
        let span = |start, end| json!({"start":{"line":1,"character":start},"end":{"line":1,"character":end}});
        let range = source_range("first\n🦀token\r\n", &span(2, 7)).unwrap();
        assert_eq!(range.start_byte, 10);
        assert_eq!(range.start_column, 5);
        assert_eq!(range.end_byte, 15);
        assert!(source_range("first\n🦀token\n", &span(1, 7)).is_none());
    }
}
