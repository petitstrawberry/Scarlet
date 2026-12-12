//! The Docker Engine API's JSON, as far as the daemon serves it, and how it
//! maps onto the guest's scbox.

use scbox_cli::{Command, Publish};
use serde::Deserialize;
use serde_json::{Value, json};

/// The part of `POST /containers/create`'s body the daemon uses.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct CreateConfig {
    pub image: String,
    pub cmd: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub env: Option<Vec<String>>,
    pub working_dir: String,
    pub tty: bool,
    pub open_stdin: bool,
    pub attach_stdin: bool,
    pub attach_stdout: bool,
    pub attach_stderr: bool,
    pub user: String,
    pub host_config: HostConfig,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct HostConfig {
    pub binds: Option<Vec<String>>,
    pub auto_remove: bool,
    /// Rows, then columns.
    pub console_size: Option<[u16; 2]>,
    pub port_bindings: Option<serde_json::Map<String, Value>>,
    pub privileged: bool,
}

impl CreateConfig {
    pub fn parse(body: &[u8]) -> Result<Self, String> {
        let config: Self = serde_json::from_slice(body).map_err(|error| error.to_string())?;
        if config.image.is_empty() {
            return Err(String::from("no image given"));
        }
        if !config.user.is_empty() && !matches!(config.user.as_str(), "root" | "0" | "0:0") {
            return Err(format!(
                "only root can run containers here, not {}",
                config.user
            ));
        }
        config.publishes()?;
        Ok(config)
    }

    /// The ports `PortBindings` publishes: `{"80/tcp": [{"HostIp": "",
    /// "HostPort": "8080"}]}`.
    pub fn publishes(&self) -> Result<Vec<Publish>, String> {
        let mut publishes = Vec::new();
        for (port, bindings) in self.host_config.port_bindings.iter().flatten() {
            let (number, protocol) = port.split_once('/').unwrap_or((port, "tcp"));
            if protocol != "tcp" {
                return Err(format!("{port}: only TCP ports can be published"));
            }

            for binding in bindings.as_array().into_iter().flatten() {
                let address = binding["HostIp"].as_str().unwrap_or_default();
                let host_port = binding["HostPort"].as_str().unwrap_or_default();
                if host_port.is_empty() {
                    return Err(format!("{port}: give the host port (-p HOST:{number})"));
                }
                let text = if address.is_empty() {
                    format!("{host_port}:{number}")
                } else {
                    format!("[{address}]:{host_port}:{number}")
                };
                publishes.push(Publish::parse(&text)?);
            }
        }
        Ok(publishes)
    }

    /// The guest's `scbox run` for this container, in the foreground: the
    /// daemon keeps the container's streams and status.
    pub fn run_command(&self, name: &str) -> Command {
        // The API's entrypoint is a list; scbox's is a program, with the rest
        // before the command.
        let (entrypoint, mut command) = match &self.entrypoint {
            Some(list) if list.is_empty() => (Some(String::new()), Vec::new()),
            Some(list) => (Some(list[0].clone()), list[1..].to_vec()),
            None => (None, Vec::new()),
        };
        command.extend(self.cmd.iter().flatten().cloned());
        Command::Run {
            detach: false,
            tty: self.tty,
            interactive: self.open_stdin,
            name: Some(name.to_owned()),
            volume: self.host_config.binds.clone().unwrap_or_default(),
            // The daemon relays published ports on the Mac itself; the
            // guest publishes their ports in the instance.
            publish: self
                .publishes()
                .unwrap_or_default()
                .iter()
                .map(|port| format!("{}:{}", port.host_port, port.container_port))
                .collect(),
            env: self.env.clone().unwrap_or_default(),
            workdir: (!self.working_dir.is_empty()).then(|| self.working_dir.clone()),
            entrypoint,
            image: self.image.clone(),
            command,
        }
    }

    /// The command line `docker ps` shows.
    pub fn command_line(&self) -> String {
        self.entrypoint
            .iter()
            .flatten()
            .chain(self.cmd.iter().flatten())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A reference as the store names it: `docker.io/library/alpine:latest`.
pub fn full_reference(name: &str) -> String {
    let (repository, tag) = match name.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => (repository, tag),
        _ => (name, "latest"),
    };
    let repository = match repository.split_once('/') {
        Some((host, _)) if host.contains('.') || host.contains(':') || host == "localhost" => {
            repository.to_owned()
        }
        Some(_) => format!("docker.io/{repository}"),
        None => format!("docker.io/library/{repository}"),
    };
    format!("{repository}:{tag}")
}

/// A reference as docker shows it: without `docker.io/library/`.
pub fn short_reference(reference: &str) -> String {
    reference
        .strip_prefix("docker.io/library/")
        .or_else(|| reference.strip_prefix("docker.io/"))
        .unwrap_or(reference)
        .to_owned()
}

/// Seconds since the epoch of an RFC 3339 time, as images give their
/// creation; 0 when it cannot be read.
pub fn epoch_seconds(time: &str) -> i64 {
    let digits = |range: std::ops::Range<usize>| -> Option<i64> { time.get(range)?.parse().ok() };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        digits(0..4),
        digits(5..7),
        digits(8..10),
        digits(11..13),
        digits(14..16),
        digits(17..19),
    ) else {
        return 0;
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let (year, month) = if month <= 2 {
        (year - 1, month + 12)
    } else {
        (year, month)
    };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month - 3) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    days * 86_400 + hour * 3_600 + minute * 60 + second
}

/// `GET /images/json`'s entries, from the guest's `scbox images --format
/// json` lines.
pub fn images(lines: &str) -> Value {
    let entries: Vec<Value> = lines
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|image| {
            let reference = image["reference"].as_str().unwrap_or_default();
            let created = image["created"].as_str().map_or(0, epoch_seconds);
            let size = image["size"].as_u64().unwrap_or(0);
            json!({
                "Id": image["config"],
                "ParentId": "",
                "RepoTags": [short_reference(reference)],
                "RepoDigests": [],
                "Created": created,
                "Size": size,
                "SharedSize": -1,
                "Labels": {},
                "Containers": -1,
            })
        })
        .collect();
    Value::Array(entries)
}

/// The 8-byte header of a multiplexed stream's frame: the stream (1 for
/// output, 2 for errors), then the length.
pub fn multiplexed(stream: u8, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(8 + data.len());
    frame.push(stream);
    frame.extend([0, 0, 0]);
    frame.extend((data.len() as u32).to_be_bytes());
    frame.extend(data);
    frame
}

/// A pull's progress, as `POST /images/create` streams it, from one line
/// the guest's scbox printed.
pub fn pull_progress(line: &str) -> Vec<u8> {
    let mut message = serde_json::to_vec(&json!({ "status": line })).unwrap_or_default();
    message.extend(b"\r\n");
    message
}

pub fn pull_error(message: &str) -> Vec<u8> {
    let mut body = serde_json::to_vec(&json!({
        "errorDetail": { "message": message },
        "error": message,
    }))
    .unwrap_or_default();
    body.extend(b"\r\n");
    body
}

/// The body of `POST /containers/{id}/exec`, as far as scbox runs it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct ExecConfig {
    pub cmd: Vec<String>,
    pub env: Option<Vec<String>>,
    pub working_dir: String,
    pub tty: bool,
    pub attach_stdin: bool,
    pub attach_stdout: bool,
    pub attach_stderr: bool,
    pub user: String,
    pub privileged: bool,
    pub console_size: Option<[u16; 2]>,
}

impl ExecConfig {
    pub fn parse(body: &[u8]) -> Result<Self, String> {
        let config: Self = serde_json::from_slice(body).map_err(|error| error.to_string())?;
        if config.cmd.is_empty() {
            return Err(String::from("No exec command specified"));
        }
        if !config.user.is_empty() && !matches!(config.user.as_str(), "root" | "0" | "0:0") {
            return Err(format!(
                "only root can run processes here, not {}",
                config.user
            ));
        }
        Ok(config)
    }

    /// The guest's scbox command that runs this in container `name`.
    pub fn command(&self, name: &str) -> Command {
        Command::Exec {
            tty: self.tty,
            interactive: self.attach_stdin,
            env: self.env.clone().unwrap_or_default(),
            workdir: (!self.working_dir.is_empty()).then(|| self.working_dir.clone()),
            id: name.to_owned(),
            command: self.cmd.clone(),
        }
    }
}

/// The body of `POST /exec/{id}/start`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct ExecStart {
    pub detach: bool,
    pub tty: bool,
    pub console_size: Option<[u16; 2]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_configs_become_scbox_exec() {
        let config = ExecConfig::parse(
            br#"{"Cmd":["sh","-c","ls -l"],"Env":["A=1"],"WorkingDir":"/tmp","Tty":true,"AttachStdin":true,"AttachStdout":true,"AttachStderr":true,"User":""}"#,
        )
        .unwrap();
        let args = config.command("abc").to_args();
        assert_eq!(
            args,
            [
                "exec",
                "--tty",
                "--interactive",
                "--env=A=1",
                "--workdir=/tmp",
                "abc",
                "sh",
                "-c",
                "ls -l"
            ]
        );
        assert!(ExecConfig::parse(br#"{"Cmd":[]}"#).is_err());
        assert!(ExecConfig::parse(br#"{"Cmd":["id"],"User":"nobody"}"#).is_err());
    }

    /// The body `docker run --rm alpine echo hi` sent (29.8.2), cut short.
    const CREATE: &str = r#"{"Hostname":"","Domainname":"","User":"","AttachStdin":false,"AttachStdout":true,"AttachStderr":true,"Tty":false,"OpenStdin":false,"StdinOnce":false,"Env":null,"Cmd":["echo","hi"],"Image":"alpine","Volumes":{},"WorkingDir":"","Entrypoint":null,"Labels":{},"HostConfig":{"Binds":null,"ContainerIDFile":"","LogConfig":{"Type":"","Config":{}},"NetworkMode":"default","PortBindings":{},"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"AutoRemove":true,"ConsoleSize":[0,0],"Devices":[]}}"#;

    #[test]
    fn a_create_body_becomes_a_foreground_run() {
        let config = CreateConfig::parse(CREATE.as_bytes()).unwrap();
        assert!(config.host_config.auto_remove);
        assert!(config.attach_stdout && !config.tty);
        let Command::Run {
            detach,
            name,
            image,
            command,
            entrypoint,
            ..
        } = config.run_command("abc")
        else {
            panic!("not a run");
        };
        assert!(!detach);
        assert_eq!(name.as_deref(), Some("abc"));
        assert_eq!(image, "alpine");
        assert_eq!(command, ["echo", "hi"]);
        assert!(entrypoint.is_none());
        assert_eq!(config.command_line(), "echo hi");
    }

    #[test]
    fn entrypoints_split_into_a_program_and_arguments() {
        let config = CreateConfig::parse(
            br#"{"Image":"x","Entrypoint":["/bin/sh","-c"],"Cmd":["echo $A"],"Env":["A=1"],"WorkingDir":"/w","HostConfig":{"Binds":["/Users/me/src:/src:ro"]}}"#,
        )
        .unwrap();
        let Command::Run {
            entrypoint,
            command,
            env,
            workdir,
            volume,
            ..
        } = config.run_command("n")
        else {
            panic!("not a run");
        };
        assert_eq!(entrypoint.as_deref(), Some("/bin/sh"));
        assert_eq!(command, ["-c", "echo $A"]);
        assert_eq!(env, ["A=1"]);
        assert_eq!(workdir.as_deref(), Some("/w"));
        assert_eq!(volume, ["/Users/me/src:/src:ro"]);
    }

    #[test]
    fn what_the_engine_cannot_do_is_refused() {
        assert!(CreateConfig::parse(br#"{"Image":""}"#).is_err());
        assert!(CreateConfig::parse(br#"{"Image":"x","User":"nobody"}"#).is_err());
        assert!(
            CreateConfig::parse(br#"{"Image":"x","HostConfig":{"PortBindings":{"80/tcp":[{}]}}}"#)
                .is_err()
        );
        assert!(
            CreateConfig::parse(
                br#"{"Image":"x","HostConfig":{"PortBindings":{"53/udp":[{"HostPort":"53"}]}}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn port_bindings_become_published_ports() {
        let config = CreateConfig::parse(
            br#"{"Image":"nginx","HostConfig":{"PortBindings":{"80/tcp":[{"HostIp":"","HostPort":"8080"}],"443/tcp":[{"HostIp":"127.0.0.1","HostPort":"8443"}]}}}"#,
        )
        .unwrap();
        let mut ports = config.publishes().unwrap();
        ports.sort_by_key(|port| port.container_port);
        assert_eq!(ports[0].host_port, 8080);
        assert_eq!(ports[0].host_address, "0.0.0.0");
        assert_eq!(ports[0].container_port, 80);
        assert_eq!(ports[1].host_address, "127.0.0.1");
        assert_eq!(ports[1].host_port, 8443);
    }

    #[test]
    fn references_gain_and_lose_docker_hub_defaults() {
        assert_eq!(full_reference("alpine"), "docker.io/library/alpine:latest");
        assert_eq!(
            full_reference("alpine:3.20"),
            "docker.io/library/alpine:3.20"
        );
        assert_eq!(full_reference("me/app"), "docker.io/me/app:latest");
        assert_eq!(full_reference("ghcr.io/me/app:v1"), "ghcr.io/me/app:v1");
        assert_eq!(
            full_reference("localhost:5000/app"),
            "localhost:5000/app:latest"
        );
        assert_eq!(
            short_reference("docker.io/library/alpine:latest"),
            "alpine:latest"
        );
        assert_eq!(short_reference("docker.io/me/app:v1"), "me/app:v1");
    }

    #[test]
    fn image_lines_become_the_image_list() {
        let lines = r#"{"reference":"docker.io/library/alpine:latest","config":"sha256:1c3b","manifest":"sha256:ca85","created":"2024-01-02T03:04:05Z","layers":1,"size":3600000}"#;
        let list = images(lines);
        assert_eq!(list[0]["RepoTags"][0], "alpine:latest");
        assert_eq!(list[0]["Id"], "sha256:1c3b");
        assert_eq!(list[0]["Size"], 3_600_000);
        assert_eq!(list[0]["Created"], 1_704_164_645);
        assert_eq!(epoch_seconds("1970-01-01T00:00:00Z"), 0);
        assert_eq!(epoch_seconds("not a time"), 0);
    }

    #[test]
    fn multiplexed_frames_carry_their_stream_and_length() {
        assert_eq!(
            multiplexed(1, b"hi\n"),
            b"\x01\x00\x00\x00\x00\x00\x00\x03hi\n"
        );
        assert_eq!(multiplexed(2, b"")[..8], [2, 0, 0, 0, 0, 0, 0, 0]);
    }
}
