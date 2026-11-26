use serde::Deserialize;
use std::{collections::BTreeSet, env, fs, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    mcp_config_source: String,
    mcp_filter: String,
    mcp_servers: Vec<String>,
    spawn_env_keys: Vec<String>,
}

pub fn compile(text: &str) -> Result<String, String> {
    let config: Config = serde_json::from_str(text).map_err(|_| "invalid local config schema")?;
    for path in [&config.mcp_config_source, &config.mcp_filter] {
        // Accept Unix-rooted example paths on Windows builders as well.
        if path.is_empty()
            || path.contains('\0')
            || !(Path::new(path).is_absolute() || path.starts_with('/'))
        {
            return Err("MCP paths must be absolute and contain no NUL".into());
        }
    }
    for (names, env_keys) in [(&config.mcp_servers, false), (&config.spawn_env_keys, true)] {
        let mut seen = BTreeSet::new();
        for name in names {
            if name.is_empty()
                || !seen.insert(name)
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || (!env_keys && b == b'-'))
                || (env_keys && name.as_bytes()[0].is_ascii_digit())
            {
                return Err("invalid or duplicate allow-list name".into());
            }
        }
    }
    Ok(format!(
        "pub const MCP_CONFIG_SOURCE: &str = {:?};\n\
         pub const MCP_FILTER: &str = {:?};\n\
         pub const MCP_SERVERS: &[&str] = &{:?};\n\
         pub const SPAWN_ENV_KEYS: &[&str] = &{:?};\n",
        config.mcp_config_source, config.mcp_filter, config.mcp_servers, config.spawn_env_keys
    ))
}

pub fn embed() {
    let manifest = env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let root = Path::new(&manifest).join("../..");
    let local = root.join("relay-local.json");
    let example = root.join("relay-local.example.json");
    for path in [&local, &example] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-changed=build_local_config.rs");
    let selected = match fs::read_to_string(&local) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::read_to_string(&example).expect("read relay-local.example.json")
        }
        Err(_) => panic!("cannot read relay-local.json"),
    };
    let out = env::var_os("OUT_DIR").unwrap();
    for (name, text) in [
        ("relay_local.rs", selected),
        (
            "relay_local_example.rs",
            fs::read_to_string(example).expect("read example"),
        ),
    ] {
        let source = compile(&text).unwrap_or_else(|reason| panic!("local config: {reason}"));
        fs::write(Path::new(&out).join(name), source).expect("write embedded local config");
    }
}
