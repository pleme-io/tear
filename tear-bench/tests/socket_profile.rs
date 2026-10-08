use std::path::{Path, PathBuf};

const PRODUCT: &[&str] = &[
    "kukaku",
    "makimono",
    "praca",
    "tamotsu",
    "tear",
    "tear-client",
    "tear-config",
    "tear-core",
    "tear-daemon",
    "tear-tmux-backend",
    "tear-types",
    "tear-ws-bridge",
];

const RAW: &[&str] = &[
    "UnixStream::connect(",
    "TcpStream::connect(",
    "TcpStream::connect_timeout(",
    ".accept()",
    ".incoming()",
];

const PROFILE_OPENS: &[(&str, usize)] = &[
    ("UnixStream::connect(", 2),
    ("TcpStream::connect(", 1),
    ("TcpStream::connect_timeout(", 1),
    (".accept()", 2),
];

const PROFILE: &str = "tear-types/src/wire/socket.rs";

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tear-bench sits in the workspace")
        .to_path_buf()
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[derive(Copy, Clone, Default)]
enum Inside {
    #[default]
    Code,
    Block(usize),
    Str,
    Raw(usize),
}

#[derive(Default)]
struct Lexer {
    depth: i64,
    inside: Inside,
}

impl Lexer {
    fn code(&mut self, line: &str) -> String {
        let b = line.as_bytes();
        let at = |i: usize| b.get(i).copied();
        let mut out = String::with_capacity(line.len());
        let mut i = 0;
        while i < b.len() {
            match self.inside {
                Inside::Raw(hashes) => {
                    if b[i] == b'"'
                        && b[i + 1..].iter().take_while(|c| **c == b'#').count() >= hashes
                    {
                        self.inside = Inside::Code;
                        i += 1 + hashes;
                    } else {
                        i += 1;
                    }
                }
                Inside::Str => match b[i] {
                    b'\\' => i += 2,
                    b'"' => {
                        self.inside = Inside::Code;
                        i += 1;
                    }
                    _ => i += 1,
                },
                Inside::Block(n) => {
                    if b[i..].starts_with(b"*/") {
                        self.inside = if n == 1 {
                            Inside::Code
                        } else {
                            Inside::Block(n - 1)
                        };
                        i += 2;
                    } else if b[i..].starts_with(b"/*") {
                        self.inside = Inside::Block(n + 1);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                Inside::Code => match b[i] {
                    b'/' if at(i + 1) == Some(b'/') => break,
                    b'/' if at(i + 1) == Some(b'*') => {
                        self.inside = Inside::Block(1);
                        i += 2;
                    }
                    b'r' if starts_raw(b, i) => {
                        let hashes = b[i + 1..].iter().take_while(|c| **c == b'#').count();
                        if at(i + 1 + hashes) == Some(b'"') {
                            self.inside = Inside::Raw(hashes);
                            out.push_str("\"\"");
                            i += 2 + hashes;
                        } else {
                            out.push('r');
                            i += 1;
                        }
                    }
                    b'"' => {
                        self.inside = Inside::Str;
                        out.push_str("\"\"");
                        i += 1;
                    }
                    b'\'' if at(i + 1) == Some(b'\\') => {
                        i += 3;
                        while i < b.len() && b[i] != b'\'' {
                            i += 1;
                        }
                        i += 1;
                    }
                    b'\'' if at(i + 2) == Some(b'\'') => i += 3,
                    c => {
                        match c {
                            b'{' => self.depth += 1,
                            b'}' => self.depth -= 1,
                            _ => {}
                        }
                        out.push(c as char);
                        i += 1;
                    }
                },
            }
        }
        out
    }
}

fn starts_raw(b: &[u8], i: usize) -> bool {
    let ident = |p: usize| b[p].is_ascii_alphanumeric() || b[p] == b'_';
    match i.checked_sub(1) {
        None => true,
        Some(p) if !ident(p) => true,
        Some(p) => b[p] == b'b' && p.checked_sub(1).is_none_or(|q| !ident(q)),
    }
}

fn product_lines(text: &str) -> Vec<(usize, String)> {
    let mut lexer = Lexer::default();
    let mut out = Vec::new();
    let mut armed = false;
    let mut skipping: Option<i64> = None;
    for (n, line) in text.lines().enumerate() {
        let before = lexer.depth;
        let code = lexer.code(line);
        if let Some(base) = skipping {
            if lexer.depth <= base {
                skipping = None;
            }
            continue;
        }
        let item = code.trim();
        let rest = item.strip_prefix("#[cfg(test)]").map(str::trim_start);
        if let Some(rest) = rest {
            armed = true;
            if rest.is_empty() {
                continue;
            }
        }
        let item = rest.unwrap_or(item);
        if armed && (item.is_empty() || item.starts_with("#[")) {
            continue;
        }
        if armed && is_module(item) {
            armed = false;
            if lexer.depth > before {
                skipping = Some(before);
            }
            continue;
        }
        armed = false;
        out.push((n + 1, code));
    }
    out
}

fn is_module(item: &str) -> bool {
    let item = item
        .strip_prefix("pub(crate) ")
        .or_else(|| item.strip_prefix("pub(super) "))
        .or_else(|| item.strip_prefix("pub "))
        .unwrap_or(item);
    item.starts_with("mod ")
}

fn raw_opens(text: &str) -> Vec<(usize, &'static str)> {
    let mut out = Vec::new();
    for (n, code) in product_lines(text) {
        for pat in RAW {
            if code.contains(pat) {
                out.push((n, *pat));
            }
        }
    }
    out
}

#[test]
fn every_tear_socket_is_opened_through_the_profile() {
    let root = workspace();
    let mut files = Vec::new();
    for c in PRODUCT {
        sources(&root.join(c).join("src"), &mut files);
    }
    assert!(files.len() > 60, "the scan read only {} files", files.len());
    let mut bypasses = Vec::new();
    let mut inside = Vec::new();
    for f in &files {
        let rel = f
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let text = std::fs::read_to_string(f).unwrap();
        for (line, pat) in raw_opens(&text) {
            if rel == PROFILE {
                inside.push(pat);
            } else {
                bypasses.push(format!("{rel}:{line} {pat}"));
            }
        }
    }
    assert!(
        bypasses.is_empty(),
        "sockets opened outside tear_types::wire::socket, so neither their buffers nor TCP_NODELAY are set: {bypasses:#?}"
    );
    for (pat, opens) in PROFILE_OPENS {
        assert!(
            inside.iter().filter(|p| *p == pat).count() >= *opens,
            "the profile itself must read as raw opens to the scan, or the scan sees nothing: {pat} in {inside:?}"
        );
    }
}

#[test]
fn the_scan_sees_a_bypass_and_skips_only_a_test_module() {
    let bypass = "fn dial(p: &Path) -> io::Result<UnixStream> {\n    UnixStream::connect(p)\n}\n";
    assert_eq!(raw_opens(bypass), vec![(2, "UnixStream::connect(")]);
    let tcp = "let (s, _) = listener.accept()?;\nlet t = TcpStream::connect(a)?;\nfor c in l.incoming() {}\nlet u = TcpStream::connect_timeout(&a, d)?;\n";
    assert_eq!(raw_opens(tcp).len(), 4);
    let tested = format!(
        "{bypass}#[cfg(test)]\nmod tests {{\n    fn t() {{ UnixStream::connect(p); }}\n}}\n"
    );
    assert_eq!(raw_opens(&tested), vec![(2, "UnixStream::connect(")]);
    let helper = "#[cfg(test)]\nfn only_in_tests() {}\nfn product() { TcpStream::connect(a); }\n";
    assert_eq!(raw_opens(helper), vec![(3, "TcpStream::connect(")]);
    assert!(raw_opens("// UnixStream::connect(p)\n").is_empty());
}

#[test]
fn the_scan_reads_the_product_code_after_a_test_module() {
    let after = "fn a() {}\n#[cfg(test)]\nmod t { fn x() { UnixStream::connect(p); } }\nfn b() { TcpStream::connect(a); }\n";
    assert_eq!(raw_opens(after), vec![(4, "TcpStream::connect(")]);
    let nested = "#[cfg(test)]\n#[allow(dead_code)]\npub(crate) mod t {\n    fn x() {\n        let s = \"}\";\n        let c = '}';\n        /* } */\n        UnixStream::connect(p);\n    }\n}\nimpl X {\n    fn y() { l.accept(); }\n}\n";
    assert_eq!(raw_opens(nested), vec![(12, ".accept()")]);
    let declared = "#[cfg(test)]\nmod tests;\nfn z() { l.incoming(); }\n";
    assert_eq!(raw_opens(declared), vec![(3, ".incoming()")]);
    let raw = "fn m() {\n    let q = r#\"{ \" }\"#;\n}\n#[cfg(test)]\nmod t {}\nfn n() { UnixStream::connect(p); }\n";
    assert_eq!(raw_opens(raw), vec![(6, "UnixStream::connect(")]);
    assert!(raw_opens("let m = \"UnixStream::connect(p) failed\";\n").is_empty());
    let spanning = "fn w() {\n    warn!(\"a {\n        brace }\");\n    let e = '\\'';\n    let u = '\\u{7b}';\n}\n#[cfg(test)]\nmod t {}\nfn v() { l.accept(); }\n";
    assert_eq!(raw_opens(spanning), vec![(9, ".accept()")]);
}
