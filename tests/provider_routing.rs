//! Which server gets the prompt of `oms-next run`, and with which key. A server on this machine
//! stands for all of them: the first part of the path says which one was meant.

#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    dead_code,
    unused_imports,
    reason = "test code; which helpers are used depends on the enabled features"
)]

#[path = "support/user_dirs.rs"]
mod user_dirs;

use std::{
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    thread::{self, JoinHandle},
};

use serde_json::Value;

/// What one server got.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    server: String,
    key: String,
    /// Empty if it is not in the body.
    model: String,
}

/// A server that refuses every request and notes it, until somebody connects and says nothing.
struct Servers {
    address: String,
    requests: JoinHandle<Vec<Request>>,
}

impl Servers {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let requests = thread::spawn(move || {
            let mut requests = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let Some(request) = read_request(&stream) else {
                    return requests;
                };
                requests.push(request);
                // The client may have gone already.
                write!(
                    stream,
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                )
                .ok();
            }
        });
        Self { address, requests }
    }

    fn requests(self) -> Vec<Request> {
        drop(TcpStream::connect(&self.address).unwrap());
        self.requests.join().unwrap()
    }
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let path = first.split_whitespace().nth(1)?;
    let server = path.trim_start_matches('/').split('/').next()?.to_owned();

    let (mut key, mut content_length) = (String::new(), 0);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let Some((name, value)) = line.trim().split_once(':') else {
            break;
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.parse().unwrap(),
            "authorization" => value.trim_start_matches("Bearer ").clone_into(&mut key),
            "x-api-key" => value.clone_into(&mut key),
            _ => {}
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let model = body["model"].as_str().unwrap_or_default().to_owned();
    Some(Request { server, key, model })
}

/// A home directory with a workspace, removed at the end of the test.
struct Home(PathBuf);

impl Home {
    fn new(label: &str) -> Self {
        let name = format!("oms-next-provider-{label}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(dir.join("workspace")).unwrap();
        fs::create_dir_all(dir.join(".oms/agent")).unwrap();
        Self(dir)
    }

    /// Send a prompt, and return what the program says on stderr. In `flags`, `config` and the
    /// values of `env`, `SERVERS` is the address.
    fn run(&self, servers: &Servers, flags: &[&str], config: &str, env: &[(&str, &str)]) -> String {
        let with_address = |text: &str| text.replace("SERVERS", &servers.address);
        let config_path = self.0.join("config.toml");
        fs::write(&config_path, with_address(config)).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_oms-next"));
        user_dirs::set_home(&mut command, &self.0);
        for name in [
            "OMS_AGENT_DIR",
            "OMS_MODEL",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_OAUTH_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_BEDROCK_ENDPOINT",
            "BEDROCK_BASE_URL",
            "AWS_PROFILE",
            "AWS_DEFAULT_PROFILE",
        ] {
            command.env_remove(name);
        }
        let output = command
            .envs(env.iter().map(|(name, value)| (*name, with_address(value))))
            .arg("--config")
            .arg(&config_path)
            .args(["run", "hello", "--workspace"])
            .arg(self.0.join("workspace"))
            .args(["--tools", "none", "--memory", "off", "--observer", "off"])
            .args(flags.iter().map(|flag| with_address(flag)))
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stderr).into_owned()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // A failed test has already reported its own problem.
        fs::remove_dir_all(&self.0).ok();
    }
}

/// The server, the key and the model of the request, or a part of the error.
type Expected = Result<[&'static str; 3], &'static str>;

/// One start of the program.
struct Case {
    flags: &'static [&'static str],
    config: &'static str,
    /// The providers with a key in the environment.
    keys: &'static [&'static str],
    has_catalog: bool,
    expected: Expected,
}

const BOTH: &[&str] = &["openai", "anthropic"];

const fn env_only(
    flags: &'static [&'static str],
    config: &'static str,
    keys: &'static [&'static str],
    expected: Expected,
) -> Case {
    Case {
        flags,
        config,
        keys,
        has_catalog: false,
        expected,
    }
}

/// With a catalog, and both keys in the environment.
const fn catalog(flags: &'static [&'static str], config: &'static str, expected: Expected) -> Case {
    Case {
        flags,
        config,
        keys: BOTH,
        has_catalog: true,
        expected,
    }
}

#[cfg(all(feature = "provider-anthropic", feature = "provider-openai"))]
#[test]
fn a_prompt_and_a_key_reach_only_the_server_that_was_chosen() {
    const ANTHROPIC: &str = "default_provider = \"anthropic\"\n";
    const ANTHROPIC_PROXY: &str =
        "default_provider = \"anthropic\"\nendpoint_override = \"http://SERVERS/proxy/v1\"\n";
    const OPENAI: &str = "default_provider = \"openai\"\n";
    const OPENAI_PROXY: &str =
        "default_provider = \"openai\"\nendpoint_override = \"http://SERVERS/proxy/v1\"\n";
    const CATALOG: &str = "default_provider = \"oms-catalog\"\n";
    const BETA: &str = "default_provider = \"oms-catalog\"\ndefault_model = \"beta/shared\"\n";
    const BETA_PROXY: &str = "default_provider = \"oms-catalog\"\ndefault_model = \"beta/shared\"\nendpoint_override = \"http://SERVERS/proxy/v1\"\n";
    const OWN_MODEL_PROXY: &str =
        "default_model = \"beta/shared\"\nendpoint_override = \"http://SERVERS/proxy/v1\"\n";
    const FLAG: &str = "http://SERVERS/flag/v1";
    const GPT: &str = "gpt-5.4";
    const CLAUDE: &str = "claude-sonnet-4-6";

    let cases = [
        // Without a catalog: flag, then config, then environment.
        env_only(&[], "", BOTH, Ok(["openai", "openai", GPT])),
        env_only(
            &[],
            "",
            &["anthropic"],
            Ok(["anthropic", "anthropic", CLAUDE]),
        ),
        env_only(
            &["--provider", "anthropic"],
            "",
            BOTH,
            Ok(["anthropic", "anthropic", CLAUDE]),
        ),
        env_only(
            &["--model", "anthropic/claude-x"],
            "",
            BOTH,
            Ok(["anthropic", "anthropic", "claude-x"]),
        ),
        env_only(&[], ANTHROPIC, BOTH, Ok(["anthropic", "anthropic", CLAUDE])),
        env_only(
            &[],
            ANTHROPIC_PROXY,
            BOTH,
            Ok(["proxy", "anthropic", CLAUDE]),
        ),
        env_only(
            &["--provider", "openai"],
            ANTHROPIC_PROXY,
            BOTH,
            Ok(["openai", "openai", GPT]),
        ),
        env_only(
            &["--endpoint", FLAG],
            ANTHROPIC_PROXY,
            BOTH,
            Ok(["flag", "anthropic", CLAUDE]),
        ),
        env_only(
            &["--provider", "openai", "--endpoint", FLAG],
            ANTHROPIC_PROXY,
            BOTH,
            Ok(["flag", "openai", GPT]),
        ),
        env_only(
            &["--provider", "oms-catalog"],
            "",
            BOTH,
            Err("does not exist"),
        ),
        // Nobody names a provider, so the catalog wins over the environment.
        catalog(&[], "", Ok(["alpha", "alpha", "shared"])),
        catalog(
            &["--model", "beta/shared"],
            "",
            Ok(["beta", "beta", "shared"]),
        ),
        catalog(&["--model", "typo"], "", Err("typo")),
        catalog(
            &["--model", "openai/gpt-5"],
            "",
            Ok(["openai", "openai", "gpt-5"]),
        ),
        catalog(
            &["--provider", "anthropic"],
            "",
            Ok(["anthropic", "anthropic", CLAUDE]),
        ),
        catalog(
            &["--provider", "oms-catalog", "--endpoint", FLAG],
            "",
            Ok(["flag", "alpha", "shared"]),
        ),
        catalog(
            &["--provider", "anthropic"],
            OWN_MODEL_PROXY,
            Ok(["anthropic", "anthropic", CLAUDE]),
        ),
        catalog(
            &["--model", "alpha/shared"],
            OWN_MODEL_PROXY,
            Ok(["alpha", "alpha", "shared"]),
        ),
        // The config names a built-in provider, so the catalog counts only by name.
        catalog(
            &["--model", "shared"],
            OPENAI,
            Ok(["openai", "openai", "shared"]),
        ),
        catalog(
            &["--model", "shared"],
            OPENAI_PROXY,
            Ok(["proxy", "openai", "shared"]),
        ),
        catalog(
            &["--model", "oms-catalog/beta/shared"],
            OPENAI_PROXY,
            Ok(["beta", "beta", "shared"]),
        ),
        catalog(
            &["--provider", "openai", "--model", "oms-catalog/shared"],
            "",
            Err("leave the provider out"),
        ),
        // The config names the catalog.
        catalog(&[], BETA_PROXY, Ok(["proxy", "beta", "shared"])),
        catalog(
            &["--provider", "oms-catalog"],
            BETA_PROXY,
            Ok(["proxy", "beta", "shared"]),
        ),
        catalog(
            &["--provider", "oms-catalog"],
            BETA,
            Ok(["beta", "beta", "shared"]),
        ),
        catalog(
            &["--model", "alpha/shared"],
            BETA_PROXY,
            Ok(["alpha", "alpha", "shared"]),
        ),
        catalog(
            &["--provider", "openai"],
            BETA_PROXY,
            Ok(["openai", "openai", GPT]),
        ),
        catalog(
            &["--model", "openai/gpt-5"],
            CATALOG,
            Ok(["gateway", "gateway", "gpt-5"]),
        ),
        catalog(
            &["--model", "anthropic/claude-x"],
            CATALOG,
            Ok(["anthropic", "anthropic", "claude-x"]),
        ),
    ];

    let home = Home::new("table");
    let models_path = home.0.join(".oms/agent/models.yml");
    let provider = |id: &str, server: &str, model: &str| {
        format!(
            "  {id}:\n    baseUrl: http://SERVERS/{server}/v1\n    apiKey: \"sk-{server}-0123456789\"\n    models:\n      - id: {model}\n"
        )
    };
    let models = [
        "providers:\n".to_owned(),
        provider("alpha", "alpha", "shared"),
        provider("beta", "beta", "shared"),
        provider("openai", "gateway", "gpt-5"),
    ]
    .concat();
    for case in cases {
        let servers = Servers::start();
        if case.has_catalog {
            fs::write(&models_path, models.replace("SERVERS", &servers.address)).unwrap();
        } else {
            fs::remove_file(&models_path).ok();
        }
        let mut env = vec![
            ("OPENAI_BASE_URL", "http://SERVERS/openai/v1"),
            ("ANTHROPIC_BASE_URL", "http://SERVERS/anthropic/v1"),
        ];
        for key in case.keys {
            env.push(match *key {
                "openai" => ("OPENAI_API_KEY", "sk-openai-0123456789"),
                _ => ("ANTHROPIC_API_KEY", "sk-anthropic-0123456789"),
            });
        }
        let stderr = home.run(&servers, case.flags, case.config, &env);
        let mut requests = servers.requests();
        // A client may try again.
        requests.dedup();
        let about = format!("{:?} with {:?}: {stderr}", case.flags, case.config);
        match case.expected {
            Ok([server, key, model]) => {
                let expected = Request {
                    server: server.to_owned(),
                    key: format!("sk-{key}-0123456789"),
                    model: model.to_owned(),
                };
                assert_eq!(requests, [expected], "{about}");
            }
            Err(part) => {
                assert_eq!(requests, [], "{about}");
                assert!(stderr.contains(part), "{about}");
            }
        }
    }
}

#[cfg(feature = "provider-bedrock")]
#[test]
fn a_bedrock_endpoint_wins_over_the_one_in_the_environment() {
    const NEW: &str = "http://SERVERS/new";
    const CONFIG: &str =
        "default_provider = \"bedrock\"\nendpoint_override = \"http://SERVERS/new\"\n";
    let bearer = ("AWS_BEARER_TOKEN_BEDROCK", "bedrock-test-token-0123456789");
    let home = Home::new("bedrock");
    for name in ["AWS_BEDROCK_ENDPOINT", "BEDROCK_BASE_URL"] {
        for (flags, config, server) in [
            (["--provider", "bedrock"].as_slice(), "", "old"),
            (&["--provider", "bedrock", "--endpoint", NEW], "", "new"),
            (&[], CONFIG, "new"),
        ] {
            let servers = Servers::start();
            let env = [bearer, (name, "http://SERVERS/old")];
            let stderr = home.run(&servers, flags, config, &env);
            let requests = servers.requests();
            assert!(!requests.is_empty(), "{name} {flags:?}: {stderr}");
            for request in requests {
                assert_eq!(request.server, server, "{name} {flags:?}");
                assert_eq!(request.key, bearer.1);
            }
        }
    }
}
