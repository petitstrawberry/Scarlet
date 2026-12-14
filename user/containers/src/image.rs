//! OCI images: references, the manifests and configuration a registry serves,
//! and the runtime configuration a container of an image runs with.
//!
//! Docker's media types are read as their OCI equivalents.

use crate::oci;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fmt;

/// Registry of references that name none, and the host serving it.
pub const DEFAULT_REGISTRY: &str = "docker.io";
const DOCKER_HUB_HOST: &str = "registry-1.docker.io";
const DEFAULT_TAG: &str = "latest";

pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
/// What a manifest request accepts, indexes and manifests of both kinds.
pub const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// A content digest, `sha256:<64 lowercase hex digits>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(String);

impl Digest {
    pub fn parse(text: &str) -> Result<Self, String> {
        let hex = text
            .strip_prefix("sha256:")
            .ok_or_else(|| format!("{text}: not a sha256 digest"))?;
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(format!("{text}: malformed digest"));
        }
        Ok(Self(text.to_owned()))
    }

    /// The digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Self::from_hasher(Sha256::new_with_prefix(bytes))
    }

    pub fn from_hasher(hasher: Sha256) -> Self {
        Self(format!("sha256:{}", hex(&hasher.finalize())))
    }

    /// The hex digits alone, for file names.
    pub fn hex(&self) -> &str {
        &self.0["sha256:".len()..]
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Digest {
    type Error = String;
    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text)
    }
}

impl From<Digest> for String {
    fn from(digest: Digest) -> String {
        digest.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// An image reference, `[REGISTRY/]REPOSITORY[:TAG][@DIGEST]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// The registry as named, `docker.io` when none is.
    pub registry: String,
    pub repository: String,
    /// `latest` when neither a tag nor a digest is given.
    pub tag: Option<String>,
    pub digest: Option<Digest>,
}

impl Reference {
    /// Parse a reference as Docker does: a first component holding `.` or
    /// `:`, or `localhost`, names the registry; Docker Hub's single-component
    /// repositories are under `library/`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let invalid = |why: &str| format!("{text}: {why}");
        let (rest, digest) = match text.split_once('@') {
            Some((rest, digest)) => (rest, Some(Digest::parse(digest)?)),
            None => (text, None),
        };
        let (registry, path) = match rest.split_once('/') {
            Some((first, path))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (first.to_owned(), path)
            }
            _ => (String::from(DEFAULT_REGISTRY), rest),
        };
        // A tag follows the last `:` after the last `/`.
        let (repository, tag) = match path.rsplit_once(':') {
            Some((repository, tag)) if !tag.contains('/') => (repository, Some(tag.to_owned())),
            _ => (path, None),
        };
        if repository.is_empty()
            || !repository.split('/').all(|part| {
                !part.is_empty()
                    && part.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'.' | b'_' | b'-')
                    })
            })
        {
            return Err(invalid("invalid repository name"));
        }
        if let Some(tag) = &tag
            && (tag.is_empty()
                || tag.len() > 128
                || tag.starts_with(['.', '-'])
                || !tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
        {
            return Err(invalid("invalid tag"));
        }
        let repository = if registry == DEFAULT_REGISTRY && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_owned()
        };
        let tag = match (tag, &digest) {
            (None, None) => Some(String::from(DEFAULT_TAG)),
            (tag, _) => tag,
        };
        Ok(Self {
            registry,
            repository,
            tag,
            digest,
        })
    }

    /// The host serving the registry's API.
    pub fn host(&self) -> &str {
        if self.registry == DEFAULT_REGISTRY {
            DOCKER_HUB_HOST
        } else {
            &self.registry
        }
    }

    /// What to ask the registry for: the digest if there is one, else the tag.
    pub fn manifest_reference(&self) -> &str {
        match (&self.digest, &self.tag) {
            (Some(digest), _) => digest.as_str(),
            (None, Some(tag)) => tag,
            (None, None) => DEFAULT_TAG,
        }
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.repository)?;
        if let Some(tag) = &self.tag {
            write!(f, ":{tag}")?;
        }
        if let Some(digest) = &self.digest {
            write!(f, "@{digest}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    #[serde(default)]
    pub media_type: String,
    pub digest: Digest,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Platform {
    pub architecture: String,
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// What a manifest request returns.
#[derive(Debug)]
pub enum Served {
    Index(Vec<Descriptor>),
    Manifest(Manifest),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Any {
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    manifests: Option<Vec<Descriptor>>,
    #[serde(default)]
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Option<Vec<Descriptor>>,
}

/// Read a manifest request's body by its media type, or by its shape when the
/// type says nothing.
pub fn parse_served(content_type: Option<&str>, body: &[u8]) -> Result<Served, String> {
    let any: Any =
        serde_json::from_slice(body).map_err(|error| format!("malformed manifest: {error}"))?;
    let kind = content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "application/json")
        .map(str::to_owned)
        .or(any.media_type);
    match (kind.as_deref(), any.manifests, any.config, any.layers) {
        (Some(OCI_INDEX | DOCKER_LIST) | None, Some(manifests), _, _) => {
            Ok(Served::Index(manifests))
        }
        (Some(OCI_MANIFEST | DOCKER_MANIFEST) | None, None, Some(config), Some(layers)) => {
            Ok(Served::Manifest(Manifest { config, layers }))
        }
        (Some(kind), _, _, _) => Err(format!("unsupported manifest type {kind}")),
        _ => Err(String::from("unrecognised manifest")),
    }
}

/// The parameters of a `WWW-Authenticate: Bearer ...` challenge.
pub fn bearer_challenge(value: &str) -> Option<Vec<(String, String)>> {
    let rest = value.trim().strip_prefix("Bearer ")?;
    let mut parameters = Vec::new();
    let mut rest = rest.trim();
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (value, after) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            match after.find(',') {
                Some(end) => (&after[..end], &after[end..]),
                None => (after, ""),
            }
        };
        parameters.push((key.trim().to_owned(), value.to_owned()));
        rest = after.trim_start().trim_start_matches(',').trim_start();
    }
    Some(parameters)
}

/// The OCI name of the architecture this program runs on.
pub fn host_architecture() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "riscv64") {
        "riscv64"
    } else if cfg!(target_arch = "x86_64") {
        "amd64"
    } else {
        "unknown"
    }
}

/// The index entry of a Linux image for `architecture`. Of arm64's variants,
/// only v8 runs here.
pub fn select_platform<'a>(
    entries: &'a [Descriptor],
    architecture: &str,
) -> Option<&'a Descriptor> {
    entries.iter().find(|entry| {
        entry.platform.as_ref().is_some_and(|platform| {
            platform.os == "linux"
                && platform.architecture == architecture
                && (architecture != "arm64"
                    || matches!(platform.variant.as_deref(), None | Some("v8")))
        })
    })
}

/// Layer compression, from a layer's media type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
}

pub fn layer_compression(media_type: &str) -> Result<Compression, String> {
    match media_type {
        "application/vnd.oci.image.layer.v1.tar"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar" => Ok(Compression::None),
        "application/vnd.oci.image.layer.v1.tar+gzip"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip"
        | "application/vnd.docker.image.rootfs.diff.tar.gzip"
        | "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip" => Ok(Compression::Gzip),
        other => Err(format!("layers of type {other} are not supported")),
    }
}

/// An image's configuration, the parts a container is run from.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ImageConfig {
    /// When the image was made (RFC 3339), if it says.
    #[serde(default)]
    pub created: Option<String>,
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub config: Option<ContainerConfig>,
    pub rootfs: RootFs,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerConfig {
    #[serde(default)]
    pub env: Option<Vec<String>>,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub labels: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RootFs {
    #[serde(rename = "type")]
    pub kind: String,
    pub diff_ids: Vec<Digest>,
}

impl ImageConfig {
    pub fn parse(body: &[u8]) -> Result<Self, String> {
        let config: Self = serde_json::from_slice(body)
            .map_err(|error| format!("malformed image configuration: {error}"))?;
        if config.rootfs.kind != "layers" {
            return Err(format!(
                "unsupported root filesystem type {}",
                config.rootfs.kind
            ));
        }
        Ok(config)
    }
}

/// The manifest's layers paired with their uncompressed digests, base first.
pub fn layers<'a>(
    manifest: &'a Manifest,
    config: &'a ImageConfig,
) -> Result<Vec<(&'a Descriptor, &'a Digest)>, String> {
    if manifest.layers.len() != config.rootfs.diff_ids.len() {
        return Err(String::from(
            "the manifest and configuration list different numbers of layers",
        ));
    }
    Ok(manifest
        .layers
        .iter()
        .zip(&config.rootfs.diff_ids)
        .collect())
}

/// What a run changes of an image's process, as docker's `run` options do.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    /// `NAME=VALUE` variables added to (or replacing) the image's.
    pub env: Vec<String>,
    /// The working directory in place of the image's.
    pub workdir: Option<String>,
    /// The program in place of the image's entrypoint; empty for none. The
    /// image's `Cmd` is not used with it, as with docker's `--entrypoint`.
    pub entrypoint: Option<String>,
}

/// The runtime configuration of a container of an image: the image's
/// command (`command` in place of its `Cmd` if given), environment and
/// working directory, with a network of its own reaching the host's.
pub fn runtime_config(image: &ImageConfig, command: &[String]) -> Result<oci::Spec, String> {
    runtime_config_with(image, command, &Overrides::default())
}

/// [`runtime_config`] with a run's `overrides`.
pub fn runtime_config_with(
    image: &ImageConfig,
    command: &[String],
    overrides: &Overrides,
) -> Result<oci::Spec, String> {
    let empty = ContainerConfig::default();
    let config = image.config.as_ref().unwrap_or(&empty);
    match config.user.as_deref().unwrap_or("") {
        "" | "root" | "0" | "0:0" | "root:root" | "root:0" | "0:root" => {}
        user => {
            return Err(format!(
                "the image runs as {user}; only images that run as root are supported"
            ));
        }
    }
    let mut args: Vec<String> = match &overrides.entrypoint {
        Some(entrypoint) if entrypoint.is_empty() => Vec::new(),
        Some(entrypoint) => vec![entrypoint.clone()],
        None => config.entrypoint.clone().unwrap_or_default(),
    };
    if !command.is_empty() {
        args.extend(command.iter().cloned());
    } else if overrides.entrypoint.is_none() {
        args.extend(config.cmd.clone().unwrap_or_default());
    }
    if args.is_empty() {
        return Err(String::from("the image has no command; give one"));
    }
    let mut spec = oci::example();
    let process = spec.process.as_mut().ok_or("no process")?;
    process.args = args;
    let added = config.env.iter().flatten().chain(&overrides.env);
    let mut merged = process.env.clone();
    for variable in added {
        let name = variable.split('=').next().unwrap_or(variable);
        merged.retain(|existing| existing.split('=').next() != Some(name));
        merged.push(variable.clone());
    }
    // Docker sets HOME from the user's passwd entry when neither the image
    // nor the run does; the user here is always root.
    if !merged.iter().any(|variable| variable.starts_with("HOME=")) {
        merged.push(String::from("HOME=/root"));
    }
    process.env = merged;
    let workdir = overrides
        .workdir
        .as_deref()
        .or(config.working_dir.as_deref());
    process.cwd = match workdir {
        Some(dir) if dir.starts_with('/') => dir.to_owned(),
        Some("") | None => String::from("/"),
        Some(dir) => format!("/{dir}"),
    };
    // A writable root of the container's own, over the image's layers.
    if let Some(root) = spec.root.as_mut() {
        root.readonly = false;
    }
    spec.annotations
        .insert(String::from(oci::NETWORK_ANNOTATION), String::from("nat"));
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(byte: char) -> String {
        format!("sha256:{}", byte.to_string().repeat(64))
    }

    #[test]
    fn references_are_normalised_as_docker_does() {
        let cases = [
            ("nginx", "docker.io", "library/nginx", Some("latest")),
            (
                "debian:bookworm",
                "docker.io",
                "library/debian",
                Some("bookworm"),
            ),
            ("user/app:1.0", "docker.io", "user/app", Some("1.0")),
            ("ghcr.io/owner/app", "ghcr.io", "owner/app", Some("latest")),
            (
                "localhost:5000/app:dev",
                "localhost:5000",
                "app",
                Some("dev"),
            ),
            ("localhost/app", "localhost", "app", Some("latest")),
        ];
        for (text, registry, repository, tag) in cases {
            let reference = Reference::parse(text).unwrap();
            assert_eq!(reference.registry, registry, "{text}");
            assert_eq!(reference.repository, repository, "{text}");
            assert_eq!(reference.tag.as_deref(), tag, "{text}");
        }
        let pinned = Reference::parse(&format!("alpine@{}", digest('a'))).unwrap();
        assert_eq!(pinned.tag, None);
        assert_eq!(pinned.manifest_reference(), digest('a'));
        assert_eq!(
            Reference::parse("nginx").unwrap().host(),
            "registry-1.docker.io"
        );
        assert_eq!(
            Reference::parse("nginx").unwrap().to_string(),
            "docker.io/library/nginx:latest"
        );
        for bad in [
            "",
            "UPPER",
            "a//b",
            "app:",
            "app@sha256:short",
            "app:.tag",
            "app:-tag",
        ] {
            assert!(Reference::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn indexes_and_manifests_are_told_apart() {
        let index = format!(
            r#"{{"schemaVersion":2,"manifests":[
                {{"mediaType":"{OCI_MANIFEST}","digest":"{}","size":1,"platform":{{"architecture":"amd64","os":"linux"}}}},
                {{"mediaType":"{OCI_MANIFEST}","digest":"{}","size":1,"platform":{{"architecture":"arm","os":"linux","variant":"v7"}}}},
                {{"mediaType":"{OCI_MANIFEST}","digest":"{}","size":1,"platform":{{"architecture":"arm64","os":"linux","variant":"v8"}}}},
                {{"mediaType":"{OCI_MANIFEST}","digest":"{}","size":1,"platform":{{"architecture":"unknown","os":"unknown"}}}}
            ]}}"#,
            digest('1'),
            digest('2'),
            digest('3'),
            digest('4')
        );
        let Served::Index(entries) = parse_served(Some(OCI_INDEX), index.as_bytes()).unwrap()
        else {
            panic!("not an index");
        };
        assert_eq!(
            select_platform(&entries, "arm64").unwrap().digest.as_str(),
            digest('3')
        );
        assert!(select_platform(&entries, "riscv64").is_none());
        // Docker's list type, and no type at all, read the same way.
        assert!(matches!(
            parse_served(Some(DOCKER_LIST), index.as_bytes()),
            Ok(Served::Index(_))
        ));
        assert!(matches!(
            parse_served(None, index.as_bytes()),
            Ok(Served::Index(_))
        ));

        let manifest = format!(
            r#"{{"schemaVersion":2,"mediaType":"{DOCKER_MANIFEST}",
               "config":{{"mediaType":"application/vnd.docker.container.image.v1+json","digest":"{}","size":2}},
               "layers":[{{"mediaType":"application/vnd.docker.image.rootfs.diff.tar.gzip","digest":"{}","size":3}}]}}"#,
            digest('c'),
            digest('d')
        );
        let Served::Manifest(manifest) =
            parse_served(Some("application/json"), manifest.as_bytes()).unwrap()
        else {
            panic!("not a manifest");
        };
        assert_eq!(manifest.layers.len(), 1);
        assert_eq!(
            layer_compression(&manifest.layers[0].media_type),
            Ok(Compression::Gzip)
        );
        assert!(layer_compression("application/vnd.oci.image.layer.v1.tar+zstd").is_err());
        assert!(parse_served(Some("application/vnd.oci.artifact"), b"{}").is_err());
    }

    #[test]
    fn digests_are_checked() {
        let text = "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(Digest::of(b"hello").as_str(), text);
        assert!(Digest::parse(&text.to_uppercase()).is_err());
        assert!(Digest::parse("md5:00").is_err());
    }

    fn image(config: &str) -> ImageConfig {
        ImageConfig::parse(
            format!(
                r#"{{"architecture":"arm64","os":"linux","config":{config},
                   "rootfs":{{"type":"layers","diff_ids":["{}"]}}}}"#,
                digest('e')
            )
            .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn containers_run_the_image_command_in_its_environment() {
        let config = image(
            r#"{"Env":["PATH=/opt/bin:/usr/bin","LANG=C.UTF-8"],
                "Entrypoint":["/docker-entrypoint.sh"],"Cmd":["nginx","-g","daemon off;"],
                "WorkingDir":"srv"}"#,
        );
        let spec = runtime_config(&config, &[]).unwrap();
        let process = spec.process.as_ref().unwrap();
        assert_eq!(
            process.args,
            ["/docker-entrypoint.sh", "nginx", "-g", "daemon off;"]
        );
        assert!(
            process
                .env
                .contains(&String::from("PATH=/opt/bin:/usr/bin"))
        );
        assert!(process.env.contains(&String::from("LANG=C.UTF-8")));
        assert_eq!(
            process
                .env
                .iter()
                .filter(|v| v.starts_with("PATH="))
                .count(),
            1
        );
        assert_eq!(process.cwd, "/srv");
        assert!(!spec.root.as_ref().unwrap().readonly);
        // The runtime accepts what is generated.
        let text = serde_json::to_string(&spec).unwrap();
        let parsed: oci::Spec = serde_json::from_str(&text).unwrap();
        let plan = oci::plan(&parsed).unwrap();
        assert!(plan.nat);

        let replaced = runtime_config(&config, &[String::from("sh")]).unwrap();
        assert_eq!(
            replaced.process.unwrap().args,
            ["/docker-entrypoint.sh", "sh"]
        );
    }

    #[test]
    fn images_without_a_command_or_running_as_another_user_are_refused() {
        let image_with = image(r#"{"Entrypoint":["/init"],"Cmd":["serve"],"Env":["A=1","B=2"]}"#);
        let overridden = runtime_config_with(
            &image_with,
            &[],
            &Overrides {
                env: vec![String::from("B=3"), String::from("C=4")],
                workdir: Some(String::from("/work")),
                entrypoint: Some(String::from("sh")),
            },
        )
        .unwrap();
        let process = overridden.process.unwrap();
        // With another entrypoint the image's Cmd is not used.
        assert_eq!(process.args, ["sh"]);
        assert!(process.env.contains(&String::from("A=1")));
        assert!(process.env.contains(&String::from("B=3")));
        assert!(!process.env.contains(&String::from("B=2")));
        assert!(process.env.contains(&String::from("C=4")));
        assert!(process.env.contains(&String::from("HOME=/root")));
        assert_eq!(process.cwd, "/work");
        let own_home = runtime_config(&image(r#"{"Cmd":["sh"],"Env":["HOME=/home"]}"#), &[])
            .unwrap()
            .process
            .unwrap();
        assert_eq!(
            own_home
                .env
                .iter()
                .filter(|v| v.starts_with("HOME="))
                .collect::<Vec<_>>(),
            ["HOME=/home"]
        );
        let no_entrypoint = runtime_config_with(
            &image_with,
            &[String::from("echo"), String::from("hi")],
            &Overrides {
                entrypoint: Some(String::new()),
                ..Overrides::default()
            },
        )
        .unwrap();
        assert_eq!(no_entrypoint.process.unwrap().args, ["echo", "hi"]);
        assert!(runtime_config(&image("{}"), &[]).is_err());
        assert!(runtime_config(&image("null"), &[String::from("sh")]).is_ok());
        assert!(runtime_config(&image(r#"{"Cmd":["sh"],"User":"nginx"}"#), &[]).is_err());
        assert!(runtime_config(&image(r#"{"Cmd":["sh"],"User":"0:0"}"#), &[]).is_ok());
    }

    #[test]
    fn challenges_are_parsed() {
        let parameters = bearer_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#,
        )
        .unwrap();
        assert_eq!(
            parameters,
            [
                (
                    String::from("realm"),
                    String::from("https://auth.docker.io/token")
                ),
                (String::from("service"), String::from("registry.docker.io")),
                (
                    String::from("scope"),
                    String::from("repository:library/nginx:pull")
                ),
            ]
        );
        assert!(bearer_challenge("Basic realm=\"x\"").is_none());
    }
}
