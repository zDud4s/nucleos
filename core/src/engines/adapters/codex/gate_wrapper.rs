//! The Codex hook wrapper that routes a tool call through the daemon's node gate.
//!
//! Codex runs a hook command with the call's JSON on stdin: through `$SHELL -c` on Unix and through
//! PowerShell on Windows (`command` and `commandWindows`). Only exit code 2 plus stderr blocks a
//! call, so the pre-tool wrapper exits 0 on exactly one path (the daemon answered `allow`) and 2 on
//! every other: `deny`, `asking`, `pending_approval` (a Codex node cannot wait for a person), a
//! timeout, a bad reply, a missing variable or token. The wrappers use shell builtins plus `curl` on
//! Unix and `Invoke-RestMethod` on Windows, never python or jq.
//!
//! The override carries only the NAMES of the environment variables. The daemon token is read from
//! the file `NUCLEOS_DAEMON_TOKEN_FILE` names, at hook time. The run is named by the Bearer key; the
//! `run_id` in the body is a claim the daemon drops, sent only because the request type requires it.

/// Builds the PowerShell wrapper. Every failure inside the `try` lands in the `catch`; the single
/// `exit 0` is guarded by the `allow` comparison, and the trailing `exit 2` covers everything else.
fn windows_script(post: bool, mcp_only: bool) -> String {
    // `mcp_only` rides in the body as a claim that can only ADD restriction (see `node_gate`).
    let mcp = if mcp_only { "mcp_only=$true;" } else { "" };
    let endpoint = if post {
        "/hooks/node-gate-post"
    } else {
        "/hooks/node-gate"
    };
    let fields = if post {
        "tool_name=$p.tool_name;tool_input=$p.tool_input;tool_response=$p.tool_response;\
         tool_use_id=$p.tool_use_id;event='PostToolUse';cwd=$p.cwd;session_id=$p.session_id"
    } else {
        "tool_name=$p.tool_name;tool_input=$p.tool_input;cwd=$p.cwd;session_id=$p.session_id"
    };
    // A post hook only reports: it never blocks, so it always ends in `exit 0`.
    let tail = if post {
        "} catch { }; exit 0"
    } else {
        // The daemon answers flat (`{"decision":"..","reason":".."}`). Codex fails open on exit 2 with
        // an empty stderr, so the message is never empty.
        "if ($r.decision -eq 'allow') { exit 0 }; \
         $m = [string]$r.reason; if (-not $m) { $m = 'decision=' + [string]$r.decision }; \
         [Console]::Error.WriteLine('nucleos gate: ' + $m) } \
         catch { [Console]::Error.WriteLine('nucleos gate: ' + $_.Exception.Message) }; exit 2"
    };
    format!(
        "$ErrorActionPreference = 'Stop'; try {{ \
         $p = [Console]::In.ReadToEnd() | ConvertFrom-Json; \
         $u = $env:NUCLEOS_DAEMON_URL; $f = $env:NUCLEOS_DAEMON_TOKEN_FILE; \
         if (-not $u -or -not $f) {{ throw 'NUCLEOS_DAEMON_URL or NUCLEOS_DAEMON_TOKEN_FILE is not set' }}; \
         $t = (Get-Content -Raw -LiteralPath $f).Trim(); \
         if (-not $t) {{ throw 'the daemon token file is empty' }}; \
         $rid = 0; [void][long]::TryParse($env:NUCLEOS_RUN_ID, [ref]$rid); \
         $b = @{{run_id=$rid;engine='codex';{mcp}{fields}}} | ConvertTo-Json -Depth 32 -Compress; \
         $r = Invoke-RestMethod -TimeoutSec 20 -Method Post -Uri ($u.TrimEnd('/') + '{endpoint}') \
         -Headers @{{Authorization=('Bearer ' + $t)}} -ContentType 'application/json' \
         -Body ([Text.Encoding]::UTF8.GetBytes($b)); {tail}"
    )
}

/// Builds the sh wrapper. The body is the stdin payload with `run_id` and `engine` injected after
/// its opening brace (Codex's payload already carries `tool_name`, `tool_input`, `cwd` and
/// `session_id`), so no JSON tool is needed. The `exit 2` comes from the shell, never from curl.
fn unix_script(post: bool, mcp_only: bool) -> String {
    let mcp = if mcp_only { r#""mcp_only":true,"# } else { "" };
    let endpoint = if post {
        "/hooks/node-gate-post"
    } else {
        "/hooks/node-gate"
    };
    let event = if post {
        r#""event":"PostToolUse","#
    } else {
        ""
    };
    // A post hook only reports: it never blocks, so every path ends in `exit 0`.
    let (fail, finish) = if post {
        ("exit 0", "exit 0")
    } else {
        (
            "exit 2",
            "case \"$a\" in *'\"decision\":\"allow\"'*|*'\"decision\": \"allow\"'*) exit 0;; esac; \
             echo \"nucleos gate: $a\" >&2; exit 2",
        )
    };
    format!(
        "u=\"$NUCLEOS_DAEMON_URL\"; f=\"$NUCLEOS_DAEMON_TOKEN_FILE\"; \
         if [ -z \"$u\" ] || [ -z \"$f\" ]; then echo 'nucleos gate: NUCLEOS_DAEMON_URL or NUCLEOS_DAEMON_TOKEN_FILE is not set' >&2; {fail}; fi; \
         t=$(tr -d ' \\t\\r\\n' < \"$f\" 2>/dev/null); \
         if [ -z \"$t\" ]; then echo 'nucleos gate: the daemon token file is empty' >&2; {fail}; fi; \
         p=$(cat); br='{{'; \
         case \"$NUCLEOS_RUN_ID\" in ''|*[!0-9]*) r=0;; *) r=$NUCLEOS_RUN_ID;; esac; \
         b=\"{{\\\"run_id\\\":$r,\\\"engine\\\":\\\"codex\\\",{mcp_escaped}{event_escaped}${{p#*\"$br\"}}\"; \
         a=$(printf '%s' \"$b\" | curl --max-time 20 -sS -H \"Authorization: Bearer $t\" \
         -H 'Content-Type: application/json' --data-binary @- \"${{u%/}}{endpoint}\") \
         || {{ echo 'nucleos gate: the request failed' >&2; {fail}; }}; {finish}",
        mcp_escaped = mcp.replace('"', "\\\""),
        event_escaped = event.replace('"', "\\\"")
    )
}

/// The `-c hooks.PreToolUse=[...]` override (or `hooks.PostToolUse` when `post`) that makes Codex
/// run the gate wrapper for every tool call. One `-c` value; both the Unix and the Windows script
/// are inside it. Quoted like `codex_deny_hook_override`: each script is a JSON string, which is a
/// valid TOML basic string.
///
/// `mcp_only` adds `"mcp_only":true` to the body the wrapper posts, so the daemon's gate also
/// refuses every tool outside the daemon's own MCP tools: one hook carries both barriers, because
/// Codex keeps only one `hooks.PreToolUse` per launch.
pub fn gate_hook_override(post: bool, mcp_only: bool) -> String {
    fn json(value: &str) -> String {
        serde_json::to_string(value).expect("serializing a string cannot fail")
    }
    let key = if post {
        "hooks.PostToolUse"
    } else {
        "hooks.PreToolUse"
    };
    format!(
        "{key}=[{{matcher=\".*\",hooks=[{{type=\"command\",command={},commandWindows={}}}]}}]",
        json(&unix_script(post, mcp_only)),
        json(&windows_script(post, mcp_only)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use toml_edit::DocumentMut;

    fn parsed(post: bool) -> DocumentMut {
        gate_hook_override(post, false)
            .parse::<DocumentMut>()
            .expect("the override is a valid TOML assignment")
    }

    fn scripts(post: bool) -> (String, String) {
        let doc = parsed(post);
        let key = if post { "PostToolUse" } else { "PreToolUse" };
        let hook = &doc["hooks"][key][0]["hooks"][0];
        (
            hook["command"].as_str().expect("command").to_owned(),
            hook["commandWindows"]
                .as_str()
                .expect("commandWindows")
                .to_owned(),
        )
    }

    #[test]
    fn the_windows_wrapper_exits_2_in_every_branch_but_allow() {
        let (_, win) = scripts(false);
        assert!(win.contains("try {") && win.contains("catch {"));
        assert_eq!(win.matches("exit 0").count(), 1, "{win}");
        assert!(
            win.contains("if ($r.decision -eq 'allow') { exit 0 }"),
            "{win}"
        );
        // Whatever follows the allow check, including the catch, ends in exit 2.
        assert!(win.trim_end().ends_with("exit 2"), "{win}");
        assert!(win.contains("-TimeoutSec 20"));
        assert!(win.contains("/hooks/node-gate'"));
    }

    #[test]
    fn the_windows_wrapper_reads_the_flat_daemon_answer() {
        let (_, win) = scripts(false);
        assert!(win.contains("$r.decision -eq 'allow'"), "{win}");
        assert!(win.contains("$r.reason"), "{win}");
        // The daemon answers `{"decision":"..","reason":".."}`; there is no nested `decision`.
        assert!(!win.contains("$r.decision.decision"), "{win}");
    }

    #[test]
    fn the_windows_wrapper_never_blocks_with_an_empty_message() {
        let (_, win) = scripts(false);
        // Codex fails open on exit 2 with an empty stderr, so the deny branch always writes a prefix.
        assert!(win.contains("'nucleos gate: ' +"), "{win}");
        assert!(
            !win.contains("WriteLine([string]$r.decision.reason)"),
            "{win}"
        );
        assert!(win.contains("'decision=' +"), "{win}");
    }

    #[cfg(windows)]
    mod live_windows {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::process::{Command, Stdio};

        /// Serves one canned reply, after reading the whole request.
        fn serve_once(reply: &'static str) -> (u16, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&seen).to_string();
                    if let Some(at) = text.find("\r\n\r\n") {
                        let length = text
                            .to_ascii_lowercase()
                            .split("content-length:")
                            .nth(1)
                            .and_then(|rest| rest.split("\r\n").next())
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if seen.len() >= at + 4 + length {
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
            (port, handle)
        }

        /// Runs the wrapper against `port`; returns the exit code and stderr.
        fn run(port: u16) -> (i32, String) {
            let token = std::env::temp_dir().join(format!("gate-wrapper-win-token-{port}"));
            std::fs::write(&token, "tok\n").unwrap();
            let (_, win) = scripts(false);
            let mut child = Command::new("powershell")
                .args(["-NoProfile", "-Command"])
                .arg(&win)
                .env("NUCLEOS_DAEMON_URL", format!("http://127.0.0.1:{port}"))
                .env("NUCLEOS_DAEMON_TOKEN_FILE", &token)
                .env("NUCLEOS_RUN_ID", "7")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"x"}}"#)
                .unwrap();
            let out = child.wait_with_output().unwrap();
            let _ = std::fs::remove_file(&token);
            (
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        }

        #[test]
        fn the_windows_wrapper_follows_the_daemon_answer() {
            let (port, server) = serve_once(r#"{"decision":"allow","reason":"ok"}"#);
            assert_eq!(run(port).0, 0);
            server.join().unwrap();

            let (port, server) = serve_once(r#"{"decision":"deny","reason":"nope"}"#);
            let (code, err) = run(port);
            assert_eq!(code, 2, "{err}");
            assert!(err.contains("nope"), "{err}");
            server.join().unwrap();

            let (port, server) = serve_once(r#"{"decision":"pending_approval","reason":"r"}"#);
            let (code, err) = run(port);
            assert_eq!(code, 2, "{err}");
            assert!(!err.trim().is_empty(), "{err}");
            server.join().unwrap();
        }
    }

    #[test]
    fn the_sh_wrapper_exits_2_on_curl_failure() {
        let (sh, _) = scripts(false);
        assert!(sh.contains("curl --max-time 20 -sS"));
        assert!(
            sh.contains("|| { echo 'nucleos gate: the request failed' >&2; exit 2; }"),
            "{sh}"
        );
        assert_eq!(sh.matches("exit 0").count(), 1, "{sh}");
        assert!(sh.trim_end().ends_with("exit 2"), "{sh}");
    }

    #[test]
    fn the_override_is_valid_toml_inline_value() {
        for post in [false, true] {
            let (sh, win) = scripts(post);
            assert!(!sh.is_empty() && !win.is_empty());
            let doc = parsed(post);
            let key = if post { "PostToolUse" } else { "PreToolUse" };
            assert_eq!(doc["hooks"][key][0]["matcher"].as_str(), Some(".*"));
            assert_eq!(
                doc["hooks"][key][0]["hooks"][0]["type"].as_str(),
                Some("command")
            );
            let endpoint = if post { "node-gate-post" } else { "node-gate'" };
            assert!(win.contains(endpoint), "{win}");
        }
    }

    #[test]
    fn the_override_carries_no_token_value() {
        let text = gate_hook_override(false, false);
        assert!(text.contains("NUCLEOS_DAEMON_TOKEN_FILE"));
        assert!(!text.contains("Bearer ey") && !text.contains("secret"));
        // The token only ever enters through a variable read at hook time.
        let (sh, win) = scripts(false);
        assert!(sh.contains("Bearer $t") && win.contains("$t)"));
    }

    #[test]
    fn the_mcp_only_variant_carries_the_field_and_the_plain_one_does_not() {
        let carries = |mcp_only: bool| {
            let doc = gate_hook_override(false, mcp_only)
                .parse::<DocumentMut>()
                .expect("valid TOML");
            let hook = &doc["hooks"]["PreToolUse"][0]["hooks"][0];
            let sh = hook["command"].as_str().unwrap().to_owned();
            let win = hook["commandWindows"].as_str().unwrap().to_owned();
            // The sh body sits inside a double-quoted shell string, so its quotes are escaped.
            (
                sh.contains(r#"\"mcp_only\":true,"#),
                win.contains("mcp_only=$true;"),
            )
        };
        assert_eq!(carries(true), (true, true));
        assert_eq!(carries(false), (false, false));
        // The variant keeps the fail-closed shape.
        let doc = gate_hook_override(false, true)
            .parse::<DocumentMut>()
            .unwrap();
        let sh = doc["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(sh.matches("exit 0").count(), 1, "{sh}");
        assert!(sh.trim_end().ends_with("exit 2"), "{sh}");
    }

    #[test]
    fn asking_is_denied() {
        let (sh, win) = scripts(false);
        for script in [&sh, &win] {
            assert!(!script.contains("asking") && !script.contains("pending_approval"));
        }
        assert_eq!(win.matches("-eq 'allow'").count(), 1);
        assert_eq!(sh.matches("exit 0").count(), 1);
        // The only `exit 0` sits behind a pattern that matches an exact `"decision":"allow"`.
        assert!(
            sh.contains("*'\"decision\":\"allow\"'*|*'\"decision\": \"allow\"'*) exit 0;; esac"),
            "{sh}"
        );
    }

    #[cfg(unix)]
    mod live {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::process::{Command, Stdio};

        fn curl_present() -> bool {
            Command::new("curl").arg("--version").output().is_ok()
        }

        /// Serves one canned reply, after reading the whole request.
        fn serve_once(reply: &'static str) -> (u16, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&seen).to_string();
                    if let Some(at) = text.find("\r\n\r\n") {
                        let length = text
                            .to_ascii_lowercase()
                            .split("content-length:")
                            .nth(1)
                            .and_then(|rest| rest.split("\r\n").next())
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if seen.len() >= at + 4 + length {
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
            (port, handle)
        }

        fn run(port: u16) -> i32 {
            let token = std::env::temp_dir().join(format!("gate-wrapper-token-{port}"));
            std::fs::write(&token, "tok\n").unwrap();
            let (sh, _) = scripts(false);
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(&sh)
                .env("NUCLEOS_DAEMON_URL", format!("http://127.0.0.1:{port}"))
                .env("NUCLEOS_DAEMON_TOKEN_FILE", &token)
                .env("NUCLEOS_RUN_ID", "7")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"ls"},"cwd":"/","session_id":"s"}"#)
                .unwrap();
            let code = child.wait().unwrap().code().unwrap_or(-1);
            let _ = std::fs::remove_file(&token);
            code
        }

        #[test]
        fn the_sh_wrapper_follows_the_daemon_answer() {
            if !curl_present() {
                return;
            }
            let (port, server) = serve_once(r#"{"decision":{"decision":"allow","reason":""}}"#);
            assert_eq!(run(port), 0);
            server.join().unwrap();

            let (port, server) = serve_once(r#"{"decision":{"decision": "deny","reason":"no"}}"#);
            assert_eq!(run(port), 2);
            server.join().unwrap();

            // A closed port: bind, take the port, drop the listener.
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            assert_eq!(run(port), 2);
        }
    }
}
