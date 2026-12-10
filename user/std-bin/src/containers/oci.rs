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
            readonly: false,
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
    pub mounts: Vec<MountStep>,
    pub binds: usize,
    pub annotations: BTreeMap<String, String>,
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
        for option in &mount.options {
            match option.as_str() {
                "bind" | "rw" | "private" | "rprivate" => {}
                "rbind" => recursive = true,
                other => return refuse_option(other),
            }
        }
        let source = *binds;
        *binds += 1;
        return Ok(MountStep::Bind {
            destination: destination.to_owned(),
            source,
            recursive,
        });
    }
    let kind = mount
        .kind
        .as_deref()
        .ok_or_else(|| format!("mount on {destination} has no type"))?;
    match (kind, destination) {
        ("proc", "/proc") | ("sysfs", "/sys") => {
            for option in &mount.options {
                if restrictions(option).is_none() {
                    return refuse_option(option);
                }
            }
            Ok(MountStep::Synthesized)
        }
        ("proc" | "sysfs", _) => Err(format!("{kind} can only be mounted at its usual place")),
        ("tmpfs", "/dev") => {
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
    if process.terminal {
        return Err(unsupported("a terminal"));
    }
    refuse_value("consoleSize", &process.console_size)?;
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
    if root.readonly {
        return Err(unsupported("a read-only root"));
    }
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
        ("readonlyPaths", &linux.readonly_paths),
        ("mountLabel", &linux.mount_label),
        ("intelRdt", &linux.intel_rdt),
        ("personality", &linux.personality),
        ("netDevices", &linux.net_devices),
        ("memoryPolicy", &linux.memory_policy),
    ] {
        refuse_value(name, value)?;
    }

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
        mounts,
        binds,
        annotations: spec.annotations.clone(),
    })
}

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
                with(|value| value["root"]["readonly"] = true.into()),
                "read-only root",
            ),
            (with(|value| value["hostname"] = "box".into()), "hostname"),
            (
                with(|value| value["process"]["terminal"] = true.into()),
                "terminal",
            ),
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
                "destination": "/cache", "type": "bind", "source": "/cache"
            }));
            value["annotations"] = serde_json::json!({ NETWORK_ANNOTATION: "nat" });
        }))
        .unwrap();
        assert_eq!(plan.binds, 2);
        assert!(plan.nat);
        assert!(matches!(
            &plan.mounts[5],
            MountStep::Bind { destination, source: 0, recursive: true } if destination == "/data"
        ));
        assert!(matches!(
            &plan.mounts[6],
            MountStep::Bind {
                source: 1,
                recursive: false,
                ..
            }
        ));
        let error = parse(&with(|value| {
            value["linux"]["namespaces"] = serde_json::json!([{ "type": "mount" }]);
            value["annotations"] = serde_json::json!({ NETWORK_ANNOTATION: "nat" });
        }))
        .unwrap_err();
        assert!(error.contains("network namespace"), "{error}");
    }
}
