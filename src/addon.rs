use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Subcommand)]
pub enum Action {
    /// Preview the conversion or emit a runnable project into a new directory.
    Convert {
        /// A manifest file or its directory, for example a checked-out add-on.
        manifest: PathBuf,
        #[arg(long)]
        options: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
        /// Publish a declared port on loopback, for example 9541/tcp.
        #[arg(long, value_name = "PORT/PROTOCOL", conflicts_with = "native")]
        publish: Vec<String>,
        /// Allow the container to use a Docker bridge instead of no network.
        #[arg(long, conflicts_with = "native")]
        network: bool,
        /// Provide private Supervisor options and readiness endpoints for Bashio.
        #[arg(long, conflicts_with = "native")]
        supervisor_options: bool,
        /// Select a locally authored, trusted native replacement recipe.
        #[arg(long)]
        native: Option<PathBuf>,
        /// Override the build host's architecture when rendering for another host.
        #[arg(long, value_parser = ["amd64", "aarch64"], conflicts_with = "native")]
        arch: Option<String>,
        /// Pin a verified registry digest instead of the manifest's tag.
        #[arg(long, conflicts_with = "native")]
        digest: Option<String>,
    },
    /// Run a trusted native project in the foreground as the current user.
    RunNative { project: PathBuf },
    #[command(hide = true)]
    ServeSupervisorOptions,
    #[command(hide = true)]
    CheckSupervisorOptions,
}

#[derive(Deserialize)]
struct Manifest {
    name: String,
    slug: String,
    version: String,
    arch: Vec<String>,
    image: Option<String>,
    #[serde(default = "default_init")]
    init: bool,
    #[serde(default)]
    map: Vec<Value>,
    #[serde(default)]
    ports: BTreeMap<String, Option<u16>>,
    #[serde(default)]
    options: Map<String, Value>,
    #[serde(default)]
    schema: Value,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}

fn default_init() -> bool {
    true
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeRecipe {
    replaces: String,
    version: String,
    executable: PathBuf,
    #[serde(default)]
    args: Vec<String>,
}

impl NativeRecipe {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.executable.is_absolute(),
            "native executable must be an absolute path"
        );
        ensure!(
            self.args.iter().all(|arg| !arg.contains('\0')),
            "native argument contains a NUL byte"
        );
        Ok(())
    }
}

#[derive(Serialize)]
struct Mount {
    directory: String,
    target: &'static str,
    read_only: bool,
}

#[derive(Serialize)]
struct Plan<'a> {
    name: &'a str,
    slug: &'a str,
    version: &'a str,
    route: &'static str,
    blockers: Vec<String>,
    image: Option<String>,
    platform: Option<&'static str>,
    network: &'static str,
    supervisor_options: bool,
    ports: Vec<String>,
    mounts: Vec<Mount>,
    native_executable: Option<&'a Path>,
    option_keys: Vec<&'a String>,
}

fn load<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let mut contents = Vec::new();
    File::open(path)?.take(262_145).read_to_end(&mut contents)?;
    ensure!(
        contents.len() <= 262_144,
        "manifest or options file exceeds 256 KiB"
    );
    // YAML also accepts the JSON manifests used by older Home Assistant apps.
    serde_yaml_ng::from_slice(&contents).with_context(|| format!("decode {}", path.display()))
}

fn manifest_file(path: PathBuf) -> Result<PathBuf> {
    if !path.is_dir() {
        return Ok(path);
    }
    let candidates: Vec<_> = ["config.yaml", "config.yml", "config.json"]
        .iter()
        .map(|file| path.join(file))
        .filter(|candidate| candidate.is_file())
        .collect();
    ensure!(
        candidates.len() == 1,
        "choose exactly one config.yaml, config.yml or config.json"
    );
    Ok(candidates.into_iter().next().unwrap())
}

pub async fn run(action: Action) -> Result<()> {
    match action {
        Action::ServeSupervisorOptions => return crate::supervisor::serve().await,
        Action::CheckSupervisorOptions => return crate::supervisor::check().await,
        _ => {}
    }
    let Action::Convert {
        manifest,
        options,
        output,
        publish,
        network,
        supervisor_options,
        native,
        arch,
        digest,
    } = action
    else {
        let Action::RunNative { project } = action else {
            unreachable!()
        };
        let project = project.canonicalize()?;
        let recipe: NativeRecipe = load(&project.join("native.json"))?;
        recipe.validate()?;
        let error = Command::new(&recipe.executable)
            .args(&recipe.args)
            .env("HOMEHUB_OPTIONS", project.join("data/options.json"))
            .env("HOMEHUB_DATA", project.join("data"))
            .current_dir(project)
            .exec();
        return Err(error).with_context(|| format!("run {}", recipe.executable.display()));
    };
    let manifest: Manifest = load(&manifest_file(manifest)?)?;
    ensure!(!manifest.name.trim().is_empty(), "missing app name");
    ensure!(
        Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}$")?.is_match(&manifest.slug),
        "invalid add-on slug"
    );
    ensure!(
        Regex::new(r"^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,127}$")?.is_match(&manifest.version),
        "invalid image version"
    );
    let overrides = options
        .map(|path| load(&path))
        .transpose()?
        .unwrap_or_default();
    let options = manifest.resolve_options(overrides)?;
    let native: Option<NativeRecipe> = native.map(|path| load(&path)).transpose()?;
    let mut plan = manifest.plan(
        &options,
        native.as_ref(),
        &publish,
        network,
        arch.as_deref(),
        digest.as_deref(),
    )?;
    if supervisor_options {
        plan.supervisor_options = true;
        if plan.network == "none" {
            plan.network = "private";
        }
    }
    println!("{}", serde_json::to_string_pretty(&plan)?);
    ensure!(plan.blockers.is_empty(), "add-on conversion is blocked");
    if let Some(output) = output {
        emit(&output, &plan, &options, manifest.init, native.as_ref())?;
        eprintln!("created project at {}", output.display());
    }
    Ok(())
}

impl Manifest {
    fn resolve_options(&self, overrides: Map<String, Value>) -> Result<Map<String, Value>> {
        let mut options = self.options.clone();
        for (key, value) in overrides {
            merge(options.entry(key).or_insert(Value::Null), value);
        }
        match &self.schema {
            Value::Object(_) => validate(&Value::Object(options.clone()), &self.schema, "options")?,
            Value::Null | Value::Bool(false) if options.is_empty() => {}
            _ => bail!("a supported options schema is required for nonempty options"),
        }
        Ok(options)
    }

    fn plan<'a>(
        &'a self,
        options: &'a Map<String, Value>,
        native: Option<&'a NativeRecipe>,
        publish: &[String],
        network: bool,
        arch: Option<&str>,
        digest: Option<&str>,
    ) -> Result<Plan<'a>> {
        let mut plan = Plan {
            name: &self.name,
            slug: &self.slug,
            version: &self.version,
            route: "native_recipe",
            blockers: Vec::new(),
            image: None,
            platform: None,
            network: "operator_managed",
            supervisor_options: false,
            ports: Vec::new(),
            mounts: Vec::new(),
            native_executable: None,
            option_keys: options.keys().collect(),
        };
        if let Some(recipe) = native {
            recipe.validate()?;
            ensure!(
                recipe.replaces == self.slug && recipe.version == self.version,
                "native recipe must match the add-on slug and exact version"
            );
            plan.native_executable = Some(&recipe.executable);
            return Ok(plan);
        }
        plan.route = "oci";
        plan.network = if network || !publish.is_empty() {
            "bridge"
        } else {
            "none"
        };
        let machine = arch.unwrap_or(match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "aarch64",
            _ => "unsupported",
        });
        if !self.arch.iter().any(|arch| arch == machine) {
            plan.blockers
                .push(format!("arch: app does not publish for {machine}"));
        }
        plan.platform = match machine {
            "amd64" => Some("linux/amd64"),
            "aarch64" => Some("linux/arm64"),
            _ => None,
        };
        if plan.platform.is_none() {
            plan.blockers
                .push("arch: importer supports amd64 and aarch64".into());
        }
        if let Some(image) = &self.image {
            let registry = image.replace("{arch}", machine);
            ensure!(Regex::new(r"^(?:[a-z0-9]+(?:[.-][a-z0-9]+)*(?::[0-9]+)?/)?[a-z0-9]+(?:[._-][a-z0-9]+)*(?:/[a-z0-9]+(?:[._-][a-z0-9]+)*)*$")?.is_match(&registry),
                "invalid untagged OCI image reference");
            plan.image = if let Some(digest) = digest {
                ensure!(
                    Regex::new(r"^sha256:[0-9a-f]{64}$")?.is_match(digest),
                    "invalid image digest"
                );
                Some(format!("{registry}@{digest}"))
            } else {
                Some(format!("{registry}:{}", self.version))
            };
        } else {
            plan.blockers
                .push("image: app requires a local source build".into());
        }

        for (key, value) in &self.other {
            if harmless_metadata(key)
                || (key != "apparmor" && disabled_requirement(value))
                || (key == "apparmor" && value == true)
            {
                continue;
            }
            plan.blockers.push(format!("{key}: requires unsupported Home Assistant runtime, host access or manifest semantics"));
        }
        for mapping in &self.map {
            match mount(mapping) {
                Ok(mapped) if !plan.mounts.iter().any(|item| item.target == mapped.target) => {
                    plan.mounts.push(mapped)
                }
                Ok(_) => plan.blockers.push("map: duplicate destination".into()),
                Err(error) => plan.blockers.push(format!("map: {error}")),
            }
        }
        let mut seen = BTreeSet::new();
        for selected in publish {
            ensure!(seen.insert(selected), "duplicate port {selected}");
            let (port, protocol) = selected
                .split_once('/')
                .context("use PORT/tcp or PORT/udp")?;
            let target: u16 = port.parse().context("invalid port number")?;
            ensure!(
                target != 0 && matches!(protocol, "tcp" | "udp"),
                "invalid published port"
            );
            let host_port = self
                .ports
                .get(selected)
                .with_context(|| format!("undeclared port {selected}"))?
                .unwrap_or(target);
            ensure!(host_port != 0, "invalid host port");
            plan.ports
                .push(format!("127.0.0.1:{host_port}:{target}/{protocol}"));
        }
        Ok(plan)
    }
}

fn harmless_metadata(key: &str) -> bool {
    matches!(
        key,
        "description"
            | "url"
            | "webui"
            | "ports_description"
            | "panel_icon"
            | "panel_title"
            | "panel_admin"
            | "startup"
            | "boot"
            | "stage"
            | "advanced"
            | "breaking_versions"
            | "timeout"
            | "backup"
            | "backup_exclude"
            | "watchdog"
            | "maintainer"
            | "documentation"
    )
}

fn disabled_requirement(value: &Value) -> bool {
    matches!(value, Value::Null | Value::Bool(false))
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(Map::is_empty)
}

fn mount(value: &Value) -> Result<Mount> {
    let (name, read_only) = if let Some(spec) = value.as_str() {
        let (name, mode) = spec.split_once(':').unwrap_or((spec, "ro"));
        ensure!(matches!(mode, "ro" | "rw"), "invalid mount access mode");
        (name, mode == "ro")
    } else if let Some(spec) = value.as_object() {
        ensure!(
            spec.keys()
                .all(|key| matches!(key.as_str(), "type" | "read_only")),
            "custom mount paths are unsupported"
        );
        let name = spec
            .get("type")
            .and_then(Value::as_str)
            .context("missing map type")?;
        let read_only = spec
            .get("read_only")
            .map(|value| value.as_bool().context("read_only must be a boolean"))
            .transpose()?
            .unwrap_or(true);
        (name, read_only)
    } else {
        bail!("invalid mount declaration");
    };
    let target = match name {
        "app_config" | "addon_config" => "/config",
        "share" => "/share",
        "ssl" => {
            ensure!(read_only, "SSL mounts must be read-only");
            "/ssl"
        }
        _ => bail!("unsupported mount type {name}"),
    };
    Ok(Mount {
        directory: name.into(),
        target,
        read_only,
    })
}

fn merge(target: &mut Value, value: Value) {
    if let (Some(original), Some(replacement)) = (target.as_object_mut(), value.as_object()) {
        for (key, field) in replacement {
            merge(
                original.entry(key.clone()).or_insert(Value::Null),
                field.clone(),
            );
        }
    } else {
        *target = value;
    }
}

fn validate(value: &Value, schema: &Value, path: &str) -> Result<()> {
    match schema {
        Value::Object(fields) => {
            let options = value
                .as_object()
                .with_context(|| format!("{path} must be an object"))?;
            for (key, input) in options {
                let kind = fields
                    .get(key)
                    .with_context(|| format!("unknown option {path}.{key}"))?;
                validate(input, kind, &format!("{path}.{key}"))?;
            }
            for (key, field) in fields {
                let optional = field.as_str().is_some_and(|kind| kind.ends_with('?'));
                ensure!(
                    optional || options.contains_key(key),
                    "required option {path}.{key} is missing"
                );
            }
        }
        Value::Array(item) => {
            ensure!(item.len() == 1, "unsupported list schema for {path}");
            let items = value
                .as_array()
                .with_context(|| format!("{path} must be a list"))?;
            for value in items {
                validate(value, &item[0], path)?;
            }
        }
        Value::String(rule) => {
            let optional = rule.ends_with('?');
            let kind = rule.strip_suffix('?').unwrap_or(rule);
            if value.is_null() && optional {
                return Ok(());
            }
            let valid = match kind {
                "str" | "password" => value.is_string(),
                "bool" => value.is_boolean(),
                "int" => value.is_i64() || value.is_u64(),
                "float" => value.is_number(),
                "port" => value
                    .as_u64()
                    .is_some_and(|port| (1..=65535).contains(&port)),
                "url" => value
                    .as_str()
                    .is_some_and(|url| url.starts_with("https://") || url.starts_with("http://")),
                _ if kind.starts_with("list(") && kind.ends_with(')') => {
                    value.as_str().is_some_and(|item| {
                        kind[5..kind.len() - 1]
                            .split('|')
                            .any(|entry| item == entry)
                    })
                }
                _ if kind.starts_with("match(") && kind.ends_with(')') => {
                    let pattern = Regex::new(&format!(r"^(?:{})", &kind[6..kind.len() - 1]))
                        .with_context(|| format!("unsupported match schema for {path}"))?;
                    value.as_str().is_some_and(|value| pattern.is_match(value))
                }
                _ => bail!("unsupported options schema for {path}: {kind}"),
            };
            ensure!(valid, "invalid {kind} for {path}");
        }
        _ => bail!("unsupported options schema for {path}"),
    }
    Ok(())
}

fn emit(
    output: &Path,
    plan: &Plan<'_>,
    options: &Map<String, Value>,
    init: bool,
    native: Option<&NativeRecipe>,
) -> Result<()> {
    DirBuilder::new()
        .mode(0o700)
        .create(output)
        .context("output must be a new directory under an existing parent")?;
    fs::create_dir(output.join("data"))?;
    write_private(&output.join("data/options.json"), options)?;
    if let Some(native) = native {
        write_private(&output.join("native.json"), native)?;
    } else {
        let mut mounts = vec![json!({"type":"bind", "source":"./data", "target":"/data"})];
        for mount in &plan.mounts {
            fs::create_dir(output.join(&mount.directory))?;
            mounts.push(json!({
                "type":"bind", "source":format!("./{}", mount.directory),
                "target":mount.target, "read_only":mount.read_only
            }));
        }
        let mut service = json!({
            "image": plan.image, "platform": plan.platform, "init": init, "volumes": mounts,
            "security_opt": ["no-new-privileges:true"], "mem_limit": "256m", "cpus": 0.5,
            "pids_limit": 128, "logging": {"driver": "json-file", "options": {"max-size":"5m", "max-file":"2"}},
        });
        if plan.network == "none" {
            service["network_mode"] = json!("none");
        }
        if !plan.ports.is_empty() {
            service["ports"] = json!(plan.ports);
        }
        let mut compose = json!({"services":{"addon":service}});
        if plan.supervisor_options {
            let token = crate::supervisor::generate_token()?;
            writeln!(
                private_file(&output.join("supervisor.env"))?,
                "SUPERVISOR_TOKEN={token}"
            )?;
            let metadata = fs::metadata(output.join("data/options.json"))?;
            let options_owner = format!("{}:{}", metadata.uid(), metadata.gid());
            compose["networks"] = json!({"options": {"internal": true}});
            let addon = &mut compose["services"]["addon"];
            addon["networks"] = if plan.network == "bridge" {
                json!(["default", "options"])
            } else {
                json!(["options"])
            };
            addon["env_file"] = json!(["./supervisor.env"]);
            addon["depends_on"] = json!({"supervisor": {"condition": "service_healthy"}});
            if plan.network == "bridge" {
                compose["networks"]["default"] = json!({});
            }
            compose["services"]["supervisor"] = json!({
                "image": concat!("homehub-supervisor-options:", env!("CARGO_PKG_VERSION")),
                "pull_policy": "never",
                "platform": plan.platform,
                "networks": ["options"],
                "env_file": ["./supervisor.env"],
                "user": options_owner,
                "volumes": [{"type":"bind", "source":"./data/options.json", "target":"/options.json", "read_only":true, "bind": {"create_host_path": false}}],
                "read_only": true,
                "security_opt": ["no-new-privileges:true"],
                "cap_drop": ["ALL"],
                "sysctls": {"net.ipv4.ip_unprivileged_port_start": "0"},
                "mem_limit": "24m",
                "pids_limit": 32,
                "healthcheck": {
                    "test": ["CMD", "/usr/local/bin/homehub", "addon", "check-supervisor-options"],
                    "interval": "1s", "timeout": "2s", "retries": 10
                }
            });
        }
        write_private(&output.join("compose.yaml"), &compose)?;
    }
    Ok(())
}

fn write_private(path: &Path, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(private_file(path)?, value)?;
    Ok(())
}

fn private_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_direct_import_is_blocked_but_a_versioned_native_recipe_is_selectable() -> Result<()> {
        let manifest: Manifest = serde_yaml_ng::from_str(
            "name: Test\nslug: example\nversion: '1.2'\narch: [amd64]\nimage: ghcr.io/test/app-{arch}\n\
             hassio_api: true\nhost_network: true\noptions: { enabled: true }\nschema: { enabled: bool }\n",
        )?;
        let options = manifest.resolve_options(Map::new())?;
        let plan = manifest.plan(&options, None, &[], false, Some("amd64"), None)?;
        assert_eq!(plan.image.as_deref(), Some("ghcr.io/test/app-amd64:1.2"));
        assert_eq!(plan.blockers.len(), 2);
        assert_eq!(plan.network, "none");
        let recipe = NativeRecipe {
            replaces: "example".into(),
            version: "1.2".into(),
            executable: "/usr/bin/true".into(),
            args: vec![],
        };
        let plan = manifest.plan(&options, Some(&recipe), &[], false, None, None)?;
        assert!(plan.blockers.is_empty());
        assert_eq!(plan.route, "native_recipe");
        assert!(
            manifest
                .resolve_options(Map::from_iter([("enabled".into(), json!("true"))]))
                .is_err()
        );
        Ok(())
    }
}
