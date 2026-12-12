//! The parts of the OCI runtime specification's `config.json` that the
//! runtime reads.
//!
//! Every field the specification defines for Linux is recognised. Fields the
//! runtime cannot honour are kept as raw values so that the daemon can refuse
//! a bundle that asks for them, instead of running it with less isolation
//! than it asked for. Fields the specification does not define for Linux are
//! refused while parsing.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Specification versions this runtime implements.
pub const OCI_VERSION: &str = "1.2.0";

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Spec {
    pub oci_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<Process>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Root>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domainname: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux: Option<Linux>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Process {
    #[serde(default)]
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_size: Option<Value>,
    pub user: User,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rlimits: Option<Value>,
    #[serde(default)]
    pub no_new_privileges: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apparmor_profile: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oom_score_adj: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selinux_label: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_priority: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_cpu_affinity: Option<Value>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub umask: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_gids: Vec<u32>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Root {
    pub path: String,
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Mount {
    pub destination: String,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid_mappings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid_mappings: Option<Value>,
}

impl Mount {
    /// The bind mount docker's `-v SOURCE:DESTINATION[:OPTIONS]` asks for,
    /// where OPTIONS is `ro` or `rw`. The source is a directory of the
    /// caller's, named by an absolute path; named volumes are not supported.
    pub fn volume(text: &str) -> Result<Self, String> {
        let mut parts = text.split(':');
        let (source, destination) = match (parts.next(), parts.next()) {
            (Some(source), Some(destination)) => (source, destination),
            _ => return Err(format!("volume {text} is not SOURCE:DESTINATION[:ro|rw]")),
        };
        let mut options = vec![String::from("rbind")];
        if let Some(mode) = parts.next() {
            match mode {
                "ro" | "rw" => options.push(mode.to_owned()),
                _ => return Err(format!("volume option {mode} is not ro or rw")),
            }
        }
        if parts.next().is_some() {
            return Err(format!("volume {text} is not SOURCE:DESTINATION[:ro|rw]"));
        }
        if !source.starts_with('/') {
            return Err(format!(
                "volume source {source} is not an absolute path; named volumes are not supported"
            ));
        }
        if !destination.starts_with('/') {
            return Err(format!(
                "volume destination {destination} is not an absolute path"
            ));
        }
        Ok(Self {
            destination: destination.to_owned(),
            kind: Some(String::from("bind")),
            source: Some(source.to_owned()),
            options,
            uid_mappings: None,
            gid_mappings: None,
        })
    }

    /// Whether the mount binds a directory of the caller's into the container.
    pub fn is_bind(&self) -> bool {
        self.kind.as_deref() == Some("bind")
            || self
                .options
                .iter()
                .any(|option| option == "bind" || option == "rbind")
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Namespace {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Linux {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<Namespace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid_mappings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid_mappings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_offsets: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroups_path: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sysctl: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seccomp: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs_propagation: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub masked_paths: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readonly_paths: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_label: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intel_rdt: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personality: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_devices: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_policy: Option<Value>,
}

/// Whether a JSON value asks for nothing: null, false, zero, or empty.
pub fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.values().all(is_empty),
    }
}

/// A configuration this runtime can run unchanged, as `runc spec` writes one
/// for runc.
pub fn example() -> Spec {
    Spec {
        oci_version: String::from(OCI_VERSION),
        process: Some(Process {
            terminal: false,
            console_size: None,
            user: User {
                uid: 0,
                gid: 0,
                umask: None,
                additional_gids: Vec::new(),
            },
            args: vec![String::from("sh")],
            env: vec![
                String::from("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
                String::from("TERM=xterm"),
            ],
            cwd: String::from("/"),
            capabilities: None,
            rlimits: None,
            no_new_privileges: false,
            apparmor_profile: None,
            oom_score_adj: None,
            scheduler: None,
            selinux_label: None,
            io_priority: None,
            exec_cpu_affinity: None,
        }),
        root: Some(Root {
            path: String::from("rootfs"),
            readonly: true,
        }),
        mounts: vec![
            mount("/proc", "proc", &[]),
            mount("/dev", "tmpfs", &["nosuid", "mode=755", "size=65536k"]),
            mount("/dev/pts", "devpts", &["nosuid", "noexec", "newinstance"]),
            mount(
                "/dev/shm",
                "tmpfs",
                &["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"],
            ),
            mount("/sys", "sysfs", &["nosuid", "noexec", "nodev"]),
        ],
        hostname: None,
        domainname: None,
        annotations: BTreeMap::new(),
        hooks: None,
        linux: Some(Linux {
            namespaces: ["mount", "network"]
                .into_iter()
                .map(|kind| Namespace {
                    kind: String::from(kind),
                    path: None,
                })
                .collect(),
            ..Linux::default()
        }),
    }
}

fn mount(destination: &str, kind: &str, options: &[&str]) -> Mount {
    Mount {
        destination: String::from(destination),
        kind: Some(String::from(kind)),
        source: Some(String::from(kind)),
        options: options.iter().map(|option| String::from(*option)).collect(),
        uid_mappings: None,
        gid_mappings: None,
    }
}

/// Annotation asking for a link to the host with masqueraded access to the
/// host's networks, in a container with its own network namespace.
pub const NETWORK_ANNOTATION: &str = "org.scarlet.network";

/// Mount restriction bits, as the kernel defines them.
pub const READ_ONLY: u32 = 1;
const NO_PRIVILEGE_GAIN: u32 = 2;
const NO_DEVICES: u32 = 4;
const NO_EXECUTE: u32 = 8;

/// What the daemon does for one entry of the configuration's mounts.
#[derive(Debug)]
pub enum MountStep {
    /// `/dev` itself: the runtime's device directory stands in for it.
    DeviceDirectory,
    /// Provided by the Linux ABI wherever the container looks.
    Synthesized,
    Tmpfs {
        destination: String,
        options: String,
        restrictions: u32,
    },
    Devpts {
        destination: String,
        restrictions: u32,
    },
    Bind {
        destination: String,
        source: usize,
        recursive: bool,
        restrictions: u32,
    },
}

/// A configuration the runtime can honour, reduced to what it does.
#[derive(Debug)]
pub struct Plan {
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub own_network: bool,
    pub nat: bool,
    /// The root filesystem is mounted read-only.
    pub readonly_root: bool,
    pub mounts: Vec<MountStep>,
    /// Directories bound read-only onto themselves once mounts are made.
    pub readonly_paths: Vec<String>,
    pub binds: usize,
    pub annotations: BTreeMap<String, String>,
    /// The process's standard streams are a terminal, its controlling one.
    pub terminal: bool,
}

fn unsupported(what: &str) -> String {
    format!("{what} is not supported")
}

fn refuse_value(name: &str, value: &Option<Value>) -> Result<(), String> {
    match value {
        Some(value) if !is_empty(value) => Err(unsupported(name)),
        _ => Ok(()),
    }
}

/// Whether `path` is absolute and names nothing through `.` or `..`.
fn is_clean_path(path: &str) -> bool {
    path.starts_with('/')
        && path
            .split('/')
            .skip(1)
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn restrictions(option: &str) -> Option<u32> {
    match option {
        "nosuid" => Some(NO_PRIVILEGE_GAIN),
        "nodev" => Some(NO_DEVICES),
        "noexec" => Some(NO_EXECUTE),
        "ro" => Some(READ_ONLY),
        "rw" => Some(0),
        _ => None,
    }
}

fn is_tmpfs_option(option: &str) -> bool {
    ["mode=", "size=", "uid=", "gid="]
        .iter()
        .any(|prefix| option.starts_with(prefix))
}

fn plan_mount(mount: &Mount, binds: &mut usize) -> Result<MountStep, String> {
    let destination = mount.destination.as_str();
    if !is_clean_path(destination) {
        return Err(format!(
            "mount destination {destination} must be a clean absolute path"
        ));
    }
    refuse_value("idmapped mounts", &mount.uid_mappings)?;
    refuse_value("idmapped mounts", &mount.gid_mappings)?;
    let refuse_option = |option: &str| -> Result<MountStep, String> {
        Err(format!(
            "mount option {option} on {destination} is not supported"
        ))
    };
    if mount.is_bind() {
        let mut recursive = false;
        let mut bits = 0;
        for option in &mount.options {
            match option.as_str() {
                "bind" | "private" | "rprivate" => {}
                "rbind" => recursive = true,
                other => match restrictions(other) {
                    Some(bit) => bits |= bit,
                    None => return refuse_option(other),
                },
            }
        }
        let source = *binds;
        *binds += 1;
        return Ok(MountStep::Bind {
            destination: destination.to_owned(),
            source,
            recursive,
            restrictions: bits,
        });
    }
    let kind = mount
        .kind
        .as_deref()
        .ok_or_else(|| format!("mount on {destination} has no type"))?;
    match (kind, destination) {
        ("proc", "/proc") | ("sysfs", "/sys") => {
            // The Linux ABI provides these by path; no mount can restrict them.
            for option in &mount.options {
                if !matches!(option.as_str(), "nosuid" | "nodev" | "noexec" | "rw") {
                    return refuse_option(option);
                }
            }
            Ok(MountStep::Synthesized)
        }
        ("proc" | "sysfs", _) => Err(format!("{kind} can only be mounted at its usual place")),
        ("tmpfs", "/dev") => {
            // The device directory holds only devices and mount points, and
            // the container cannot change it: it is at least as strict as
            // any of these options asks.
            for option in &mount.options {
                if restrictions(option).is_none() && !is_tmpfs_option(option) {
                    return refuse_option(option);
                }
            }
            Ok(MountStep::DeviceDirectory)
        }
        ("tmpfs", _) => {
            let mut bits = 0;
            let mut passed = Vec::new();
            for option in &mount.options {
                if let Some(bit) = restrictions(option) {
                    bits |= bit;
                } else if is_tmpfs_option(option) {
                    passed.push(option.as_str());
                } else {
                    return refuse_option(option);
                }
            }
            Ok(MountStep::Tmpfs {
                destination: destination.to_owned(),
                options: passed.join(","),
                restrictions: bits,
            })
        }
        ("devpts", _) => {
            let mut bits = 0;
            for option in &mount.options {
                if let Some(bit) = restrictions(option) {
                    bits |= bit;
                } else if option != "newinstance" {
                    // Every devpts mount is a new instance.
                    return refuse_option(option);
                }
            }
            Ok(MountStep::Devpts {
                destination: destination.to_owned(),
                restrictions: bits,
            })
        }
        (other, _) => Err(format!("{other} mounts are not supported")),
    }
}

pub fn plan(spec: &Spec) -> Result<Plan, String> {
    if !spec.oci_version.starts_with("1.") {
        return Err(format!("OCI version {} is not supported", spec.oci_version));
    }
    let process = spec
        .process
        .as_ref()
        .ok_or("the configuration has no process")?;
    // The size is the terminal's, which the client that made it sets.
    let _ = &process.console_size;
    if process.user.umask.is_some() {
        return Err(unsupported("umask"));
    }
    refuse_value("capabilities", &process.capabilities)?;
    refuse_value("rlimits", &process.rlimits)?;
    if process.no_new_privileges {
        return Err(unsupported("noNewPrivileges"));
    }
    refuse_value("apparmorProfile", &process.apparmor_profile)?;
    refuse_value("oomScoreAdj", &process.oom_score_adj)?;
    refuse_value("scheduler", &process.scheduler)?;
    refuse_value("selinuxLabel", &process.selinux_label)?;
    refuse_value("ioPriority", &process.io_priority)?;
    refuse_value("execCPUAffinity", &process.exec_cpu_affinity)?;
    if process.args.is_empty() {
        return Err(String::from("the process has no arguments"));
    }
    if !process.cwd.starts_with('/') {
        return Err(String::from("the working directory must be absolute"));
    }
    let root = spec.root.as_ref().ok_or("the configuration has no root")?;
    if spec
        .hostname
        .as_deref()
        .is_some_and(|name| !name.is_empty())
    {
        return Err(unsupported("hostname"));
    }
    if spec
        .domainname
        .as_deref()
        .is_some_and(|name| !name.is_empty())
    {
        return Err(unsupported("domainname"));
    }
    refuse_value("hooks", &spec.hooks)?;

    let default_linux = Linux::default();
    let linux = spec.linux.as_ref().unwrap_or(&default_linux);
    let mut own_mounts = false;
    let mut own_network = false;
    for namespace in &linux.namespaces {
        if namespace.path.is_some() {
            return Err(unsupported("joining an existing namespace"));
        }
        match namespace.kind.as_str() {
            "mount" => own_mounts = true,
            "network" => own_network = true,
            other => return Err(format!("{other} namespaces are not supported")),
        }
    }
    // Every container has a View of its own.
    if !own_mounts {
        return Err(String::from(
            "the container must have a mount namespace of its own",
        ));
    }
    for (name, value) in [
        ("uidMappings", &linux.uid_mappings),
        ("gidMappings", &linux.gid_mappings),
        ("timeOffsets", &linux.time_offsets),
        ("devices", &linux.devices),
        ("cgroupsPath", &linux.cgroups_path),
        ("resources", &linux.resources),
        ("unified", &linux.unified),
        ("sysctl", &linux.sysctl),
        ("seccomp", &linux.seccomp),
        ("rootfsPropagation", &linux.rootfs_propagation),
        ("maskedPaths", &linux.masked_paths),
        ("mountLabel", &linux.mount_label),
        ("intelRdt", &linux.intel_rdt),
        ("personality", &linux.personality),
        ("netDevices", &linux.net_devices),
        ("memoryPolicy", &linux.memory_policy),
    ] {
        refuse_value(name, value)?;
    }

    let readonly_paths = match &linux.readonly_paths {
        None => Vec::new(),
        Some(value) => {
            let paths: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|_| String::from("readonlyPaths must be a list of paths"))?;
            for path in &paths {
                if !is_clean_path(path) {
                    return Err(format!(
                        "readonly path {path} must be a clean absolute path"
                    ));
                }
                if path == "/proc"
                    || path == "/sys"
                    || path.starts_with("/proc/")
                    || path.starts_with("/sys/")
                {
                    return Err(format!(
                        "readonly path {path} is provided by the Linux ABI and cannot be restricted"
                    ));
                }
            }
            paths
        }
    };

    let nat = match spec.annotations.get(NETWORK_ANNOTATION).map(String::as_str) {
        None | Some("none") => false,
        Some("nat") if own_network => true,
        Some("nat") => {
            return Err(format!(
                "{NETWORK_ANNOTATION}=nat needs a network namespace"
            ));
        }
        Some(other) => {
            return Err(format!("{NETWORK_ANNOTATION}={other} is not supported"));
        }
    };

    let mut binds = 0;
    let mounts = spec
        .mounts
        .iter()
        .map(|mount| plan_mount(mount, &mut binds))
        .collect::<Result<_, _>>()?;
    Ok(Plan {
        args: process.args.clone(),
        env: process.env.clone(),
        cwd: process.cwd.clone(),
        uid: process.user.uid,
        gid: process.user.gid,
        groups: process.user.additional_gids.clone(),
        own_network,
        nat,
        readonly_root: root.readonly,
        mounts,
        readonly_paths,
        binds,
        annotations: spec.annotations.clone(),
        terminal: process.terminal,
    })
}

/// The command line that runs a script starting `#!` with its interpreter,
/// as the kernel builds it when a script is executed by path: the
/// interpreter, its one optional argument, the script's path, then the
/// arguments after the script's name. `None` when `header` (the start of
/// the file) is no script.
pub fn script_command(
    header: &[u8],
    path: &str,
    args: &[String],
) -> Option<Result<Vec<String>, String>> {
    let line = header.strip_prefix(b"#!")?;
    let end = line
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(line.len());
    let Ok(line) = std::str::from_utf8(&line[..end]) else {
        return Some(Err(format!("{path}: invalid script interpreter")));
    };
    let line = line.trim();
    let (interpreter, argument) = match line.split_once(char::is_whitespace) {
        Some((interpreter, argument)) => (interpreter, Some(argument.trim())),
        None => (line, None),
    };
    if !interpreter.starts_with('/') {
        return Some(Err(format!("{path}: invalid script interpreter")));
    }
    let mut command = vec![interpreter.to_owned()];
    command.extend(
        argument
            .filter(|argument| !argument.is_empty())
            .map(str::to_owned),
    );
    command.push(path.to_owned());
    command.extend(args.iter().skip(1).cloned());
    Some(Ok(command))
}

/// The paths to try, in order, for the program a container runs. As runc
/// does, a name without a slash is looked up in the process's PATH, and a
/// relative path is taken from the working directory.
pub fn executable_candidates(plan: &Plan) -> Vec<String> {
    program_candidates(&plan.args[0], &plan.env, &plan.cwd)
}

/// The paths to try for `program`, with environment `env` and working
/// directory `cwd`, as `executable_candidates` does for a container's own.
pub fn program_candidates(program: &str, env: &[String], cwd: &str) -> Vec<String> {
    let join = |directory: &str| format!("{}/{program}", directory.trim_end_matches('/'));
    if program.starts_with('/') {
        return vec![program.to_owned()];
    }
    if program.contains('/') {
        return vec![join(cwd)];
    }
    let path = env
        .iter()
        .rev()
        .find_map(|entry| entry.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    path.split(':')
        .filter(|directory| directory.starts_with('/'))
        .map(join)
        .collect()
}

/// The search path when the process names none.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Plan, String> {
        let spec: Spec = serde_json::from_str(text).map_err(|error| error.to_string())?;
        plan(&spec)
    }

    fn with(change: impl FnOnce(&mut Value)) -> String {
        let mut value = serde_json::to_value(example()).unwrap();
        change(&mut value);
        value.to_string()
    }

    #[test]
    fn the_example_configuration_is_accepted() {
        let plan = parse(&with(|_| {})).unwrap();
        assert_eq!(plan.args, ["sh"]);
        assert!(!plan.terminal);
        let with_terminal = parse(&with(|value| {
            value["process"]["terminal"] = true.into();
            value["process"]["consoleSize"] = serde_json::json!({"height": 24, "width": 80});
        }))
        .unwrap();
        assert!(with_terminal.terminal);
        assert!(plan.own_network);
        assert!(!plan.nat);
        assert_eq!(plan.binds, 0);
        assert!(matches!(plan.mounts[1], MountStep::DeviceDirectory));
        assert!(matches!(
            &plan.mounts[2],
            MountStep::Devpts { destination, restrictions }
                if destination == "/dev/pts" && *restrictions == NO_PRIVILEGE_GAIN | NO_EXECUTE
        ));
        assert!(matches!(
            &plan.mounts[3],
            MountStep::Tmpfs { destination, options, restrictions }
                if destination == "/dev/shm"
                    && options == "mode=1777,size=65536k"
                    && *restrictions == NO_PRIVILEGE_GAIN | NO_EXECUTE | NO_DEVICES
        ));
    }

    #[test]
    fn volumes_become_bind_mounts_the_plan_accepts() {
        let volume = Mount::volume("/srv/data:/data:ro").unwrap();
        assert_eq!(volume.destination, "/data");
        assert_eq!(volume.source.as_deref(), Some("/srv/data"));
        assert_eq!(volume.options, ["rbind", "ro"]);
        assert!(volume.is_bind());
        assert_eq!(Mount::volume("/a:/b").unwrap().options, ["rbind"]);
        for bad in ["data:/data", "/a:b", "/a", "/a:/b:rx", "/a:/b:ro:x"] {
            assert!(Mount::volume(bad).is_err(), "{bad}");
        }

        let mut spec = example();
        spec.mounts.push(volume);
        spec.mounts.push(Mount::volume("/src:/work").unwrap());
        let plan = plan(&spec).unwrap();
        assert_eq!(plan.binds, 2);
        assert!(plan.mounts.iter().any(|step| matches!(
            step,
            MountStep::Bind { destination, source: 0, recursive: true, restrictions }
                if destination == "/data" && *restrictions == READ_ONLY
        )));
        assert!(plan.mounts.iter().any(|step| matches!(
            step,
            MountStep::Bind { destination, source: 1, recursive: true, restrictions: 0 }
                if destination == "/work"
        )));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let error = parse(&with(|value| value["windows"] = serde_json::json!({}))).unwrap_err();
        assert!(error.contains("windows"), "{error}");
        let error = parse(&with(|value| value["process"]["shell"] = true.into())).unwrap_err();
        assert!(error.contains("shell"), "{error}");
    }

    #[test]
    fn requests_for_isolation_the_runtime_lacks_are_refused() {
        for (change, expected) in [
            (
                with(|value| {
                    value["linux"]["namespaces"]
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::json!({ "type": "pid" }))
                }),
                "pid namespaces",
            ),
            (
                with(|value| value["linux"]["readonlyPaths"] = serde_json::json!(["/proc/sys"])),
                "provided by the Linux ABI",
            ),
            (
                with(|value| {
                    value["mounts"][0]["options"] = serde_json::json!(["ro"]);
                }),
                "ro on /proc",
            ),
            (with(|value| value["hostname"] = "box".into()), "hostname"),
            (
                with(|value| value["process"]["noNewPrivileges"] = true.into()),
                "noNewPrivileges",
            ),
            (
                with(|value| {
                    value["process"]["capabilities"] =
                        serde_json::json!({ "bounding": ["CAP_KILL"] })
                }),
                "capabilities",
            ),
            (
                with(|value| value["linux"]["maskedPaths"] = serde_json::json!(["/proc/kcore"])),
                "maskedPaths",
            ),
            (
                with(|value| {
                    value["linux"]["namespaces"] = serde_json::json!([
                        { "type": "mount", "path": "/proc/1/ns/mnt" }
                    ])
                }),
                "existing namespace",
            ),
            (
                with(|value| value["linux"]["namespaces"] = serde_json::json!([])),
                "mount namespace",
            ),
            (
                with(|value| {
                    value["mounts"]
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::json!({
                            "destination": "/dev/mqueue", "type": "mqueue", "source": "mqueue"
                        }))
                }),
                "mqueue mounts",
            ),
            (
                with(|value| {
                    value["mounts"][2]["options"] = serde_json::json!(["gid=5"]);
                }),
                "gid=5",
            ),
            (
                with(|value| {
                    value["mounts"]
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::json!({
                            "destination": "/data/../etc", "type": "tmpfs"
                        }))
                }),
                "clean absolute path",
            ),
        ] {
            let error = parse(&change).unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[test]
    fn empty_values_ask_for_nothing() {
        let plan = parse(&with(|value| {
            value["linux"]["maskedPaths"] = serde_json::json!([]);
            value["process"]["capabilities"] = serde_json::json!({ "bounding": [] });
            value["hostname"] = "".into();
        }));
        assert!(plan.is_ok());
    }

    #[test]
    fn bind_mounts_are_numbered_in_order_and_nat_needs_a_network() {
        let plan = parse(&with(|value| {
            let mounts = value["mounts"].as_array_mut().unwrap();
            mounts.push(serde_json::json!({
                "destination": "/data", "source": "data", "options": ["rbind", "rw"]
            }));
            mounts.push(serde_json::json!({
                "destination": "/cache", "type": "bind", "source": "/cache",
                "options": ["ro", "nosuid"]
            }));
            value["annotations"] = serde_json::json!({ NETWORK_ANNOTATION: "nat" });
        }))
        .unwrap();
        assert_eq!(plan.binds, 2);
        assert!(plan.nat);
        assert!(matches!(
            &plan.mounts[5],
            MountStep::Bind { destination, source: 0, recursive: true, restrictions: 0 }
                if destination == "/data"
        ));
        assert!(matches!(
            &plan.mounts[6],
            MountStep::Bind { source: 1, recursive: false, restrictions, .. }
                if *restrictions == READ_ONLY | NO_PRIVILEGE_GAIN
        ));
        let error = parse(&with(|value| {
            value["linux"]["namespaces"] = serde_json::json!([{ "type": "mount" }]);
            value["annotations"] = serde_json::json!({ NETWORK_ANNOTATION: "nat" });
        }))
        .unwrap_err();
        assert!(error.contains("network namespace"), "{error}");
    }

    #[test]
    fn read_only_roots_and_paths_are_planned() {
        let plan = parse(&with(|value| {
            value["root"]["readonly"] = true.into();
            value["linux"]["readonlyPaths"] = serde_json::json!(["/etc", "/usr/share"]);
            value["mounts"][3]["options"] = serde_json::json!(["ro", "nosuid", "size=1m"]);
        }))
        .unwrap();
        assert!(plan.readonly_root);
        assert_eq!(plan.readonly_paths, ["/etc", "/usr/share"]);
        assert!(matches!(
            &plan.mounts[3],
            MountStep::Tmpfs { options, restrictions, .. }
                if options == "size=1m" && *restrictions == READ_ONLY | NO_PRIVILEGE_GAIN
        ));
        let error = parse(&with(|value| {
            value["linux"]["readonlyPaths"] = serde_json::json!(["etc"]);
        }))
        .unwrap_err();
        assert!(error.contains("clean absolute path"), "{error}");
    }

    #[test]
    fn scripts_run_through_their_interpreter() {
        let args = [String::from("entry"), String::from("nginx")];
        assert_eq!(
            script_command(b"#!/bin/sh\necho\n", "/entry", &args),
            Some(Ok(vec![
                String::from("/bin/sh"),
                String::from("/entry"),
                String::from("nginx")
            ]))
        );
        assert_eq!(
            script_command(b"#! /usr/bin/env  python3 -u\n", "/s", &args[..1]),
            Some(Ok(vec![
                String::from("/usr/bin/env"),
                String::from("python3 -u"),
                String::from("/s")
            ]))
        );
        assert!(script_command(b"\x7fELF", "/bin/sh", &args).is_none());
        assert!(matches!(
            script_command(b"#!sh\n", "/s", &args),
            Some(Err(_))
        ));
    }

    #[test]
    fn programs_are_found_through_path_or_the_working_directory() {
        let mut spec = example();
        let process = spec.process.as_mut().unwrap();
        process.env = vec![String::from("PATH=/opt/bin::relative:/usr/bin/")];
        process.cwd = String::from("/work/");
        process.args = vec![String::from("sleep")];
        assert_eq!(
            executable_candidates(&plan(&spec).unwrap()),
            ["/opt/bin/sleep", "/usr/bin/sleep"]
        );
        spec.process.as_mut().unwrap().args = vec![String::from("./run")];
        assert_eq!(
            executable_candidates(&plan(&spec).unwrap()),
            ["/work/./run"]
        );
        spec.process.as_mut().unwrap().args = vec![String::from("/bin/true")];
        assert_eq!(executable_candidates(&plan(&spec).unwrap()), ["/bin/true"]);
        let process = spec.process.as_mut().unwrap();
        process.env.clear();
        process.args = vec![String::from("sh")];
        assert_eq!(
            executable_candidates(&plan(&spec).unwrap())[0],
            "/usr/local/sbin/sh"
        );
    }
}
