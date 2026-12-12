//! scbox: pull OCI images from registries and run containers of them, as
//! docker does over a lower-level runtime.
//!
//! ```text
//! scbox pull IMAGE
//! scbox images
//! scbox rmi IMAGE
//! scbox run [--detach] [-it] [--name ID] IMAGE [COMMAND [ARG...]]
//! scbox ps
//! scbox stop ID
//! scbox rm [--force] ID
//! ```
//!
//! scbox talks to scontainerd as scrun does; scrun stays the runc-like
//! command for OCI bundles.
//!
//! An image is pulled into the store under /var/lib/scbox, its layers
//! unpacked there once each. `run` hands scontainerd the layers' directories,
//! topmost first; the daemon stacks them as an overlay with a writable layer
//! of the container's own, and runs the image's command in it, as scrun runs
//! a bundle. The container has a network of its own that reaches the host's.

mod registry;
mod store;
mod volumes;

use clap::Parser;
use registry::Registry;
use scarlet_containers::image::{
    self, Digest, ImageConfig, Reference, Served, host_architecture, layer_compression,
    parse_served, select_platform,
};
use scarlet_containers::protocol::{
    Creation, Execution, PORTS_ANNOTATION, PortMapping, Reply, Request, VOLUMES_ANNOTATION,
};
use scarlet_containers::{client, oci};
use scarlet_os::environment::VfsView;
use scarlet_os::ipc::{
    EventInfo, event_types, process_control, register_event_handler, unregister_event_handler,
};
use scbox_cli::{Cli, Command, VolumeAction};
use std::io::Write;
use std::num::NonZeroU32;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use store::Store;

/// Exit status when the container could not be started (as `docker run`).
const START_FAILED: u8 = 125;

const CUSTOM_RANDOM_ERROR: u32 = getrandom::Error::CUSTOM_START + 1;

getrandom::register_custom_getrandom!(scarlet_getrandom);

fn scarlet_getrandom(destination: &mut [u8]) -> Result<(), getrandom::Error> {
    let mut offset = 0usize;
    while offset < destination.len() {
        // SAFETY: the rest of the destination is exclusively borrowed and
        // writable for exactly the length given until the call returns.
        let result = unsafe {
            scarlet_sys::syscall3(
                scarlet_sys::Syscall::GetRandom,
                destination[offset..].as_mut_ptr() as usize,
                destination.len() - offset,
                scarlet_sys::GET_RANDOM_FLAG_REQUIRE_ENTROPY,
            )
        };
        if result == usize::MAX || result == 0 || result > destination.len() - offset {
            let code = NonZeroU32::new(CUSTOM_RANDOM_ERROR).expect("non-zero error code");
            return Err(getrandom::Error::from(code));
        }
        offset += result;
    }
    Ok(())
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// Pull `reference` into the store and record it.
fn pull(store: &Store, reference: &Reference) -> Result<store::Image, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    let record = runtime.block_on(fetch(store, reference))?;
    let mut images = store.images()?;
    images.insert(reference.to_string(), record.clone());
    store.set_images(&images)?;
    Ok(record)
}

async fn fetch(store: &Store, reference: &Reference) -> Result<store::Image, String> {
    let architecture = host_architecture();
    let mut registry = Registry::new(reference)?;
    let (kind, body) = registry.manifest(reference.manifest_reference()).await?;
    if let Some(digest) = &reference.digest
        && Digest::of(&body) != *digest
    {
        return Err(format!("{digest}: the manifest does not match the digest"));
    }
    let (manifest_digest, manifest_body, manifest) = match parse_served(kind.as_deref(), &body)? {
        Served::Manifest(manifest) => (Digest::of(&body), body, manifest),
        Served::Index(entries) => {
            let entry = select_platform(&entries, architecture)
                .ok_or_else(|| format!("{reference} has no linux/{architecture} image"))?;
            let (kind, body) = registry.manifest(entry.digest.as_str()).await?;
            if Digest::of(&body) != entry.digest {
                return Err(format!(
                    "{}: the manifest does not match the digest",
                    entry.digest
                ));
            }
            match parse_served(kind.as_deref(), &body)? {
                Served::Manifest(manifest) => (entry.digest.clone(), body, manifest),
                Served::Index(_) => return Err(String::from("an index inside an index")),
            }
        }
    };
    let config_body = registry.blob(&manifest.config.digest).await?;
    let config = ImageConfig::parse(&config_body)?;
    if config.os != "linux" || config.architecture != architecture {
        return Err(format!(
            "{reference} is for {}/{}, not linux/{architecture}",
            config.os, config.architecture
        ));
    }
    let layers = image::layers(&manifest, &config)?;
    let count = layers.len();
    for (index, (layer, diff_id)) in layers.into_iter().enumerate() {
        let label = format!("[{}/{count}] {}", index + 1, &layer.digest.hex()[..12]);
        if store.layer_path(diff_id).exists() {
            println!("{label}: already unpacked");
            continue;
        }
        let compression = layer_compression(&layer.media_type)?;
        let blob = store.blob_path(&layer.digest);
        if !blob.exists() {
            let scratch = store.scratch("download");
            let mut shown = 0;
            let result = registry
                .download(&layer.digest, layer.size, &scratch, |received, size| {
                    if received >= shown + 1_000_000 || received == size {
                        shown = received;
                        eprint!(
                            "\r{label}: downloading {} of {}",
                            megabytes(received),
                            megabytes(size)
                        );
                        let _ = std::io::stderr().flush();
                    }
                })
                .await;
            eprintln!();
            if let Err(error) = result {
                let _ = std::fs::remove_file(&scratch);
                return Err(error);
            }
            std::fs::rename(&scratch, &blob)
                .map_err(|error| format!("{}: {error}", blob.display()))?;
        }
        println!("{label}: unpacking");
        let unpacked = store.unpack(&blob, compression, diff_id)?;
        if unpacked.skipped > 0 {
            println!(
                "{label}: left out {} device or FIFO entries",
                unpacked.skipped
            );
        }
    }
    store.write_blob(&manifest_digest, &manifest_body)?;
    store.write_blob(&manifest.config.digest, &config_body)?;
    println!("{reference}: pulled {manifest_digest}");
    Ok(store::Image {
        manifest: manifest_digest,
        config: manifest.config.digest,
    })
}

/// Whether a `--format` asks for JSON; any other format is refused.
fn json(format: Option<&str>) -> Result<bool, String> {
    match format {
        None => Ok(false),
        Some("json") => Ok(true),
        Some(other) => Err(format!("format {other} is not supported; use json")),
    }
}

fn list(store: &Store, json_lines: bool) -> Result<(), String> {
    if json_lines {
        for (reference, record) in store.images()? {
            let config = store
                .read_blob(&record.config)
                .and_then(|body| ImageConfig::parse(&body))
                .ok();
            let size: u64 = store
                .read_blob(&record.manifest)
                .ok()
                .and_then(|body| match parse_served(None, &body) {
                    Ok(Served::Manifest(manifest)) => {
                        Some(manifest.layers.iter().map(|layer| layer.size).sum())
                    }
                    _ => None,
                })
                .unwrap_or(0);
            let line = serde_json::json!({
                "reference": reference,
                "config": record.config.to_string(),
                "manifest": record.manifest.to_string(),
                "created": config.as_ref().and_then(|config| config.created.clone()),
                "layers": config.as_ref().map(|config| config.rootfs.diff_ids.len()),
                "size": size,
            });
            println!("{line}");
        }
        return Ok(());
    }
    println!("{:<48} {:<12} {:>6}", "IMAGE", "ID", "LAYERS");
    for (reference, record) in store.images()? {
        let layers = store
            .read_blob(&record.config)
            .and_then(|body| ImageConfig::parse(&body))
            .map(|config| config.rootfs.diff_ids.len().to_string())
            .unwrap_or_else(|_| String::from("?"));
        println!(
            "{reference:<48} {:<12} {layers:>6}",
            &record.config.hex()[..12]
        );
    }
    Ok(())
}

fn remove(store: &Store, reference: &Reference) -> Result<(), String> {
    let mut images = store.images()?;
    if images.remove(&reference.to_string()).is_none() {
        return Err(format!("{reference} is not in the store"));
    }
    store.set_images(&images)?;
    let mut blobs = Vec::new();
    let mut layers = Vec::new();
    for record in images.values() {
        blobs.push(record.manifest.clone());
        blobs.push(record.config.clone());
        if let Ok(body) = store.read_blob(&record.manifest)
            && let Ok(Served::Manifest(manifest)) = parse_served(None, &body)
        {
            blobs.extend(manifest.layers.into_iter().map(|layer| layer.digest));
        }
        if let Ok(config) = store
            .read_blob(&record.config)
            .and_then(|body| ImageConfig::parse(&body))
        {
            layers.extend(config.rootfs.diff_ids);
        }
    }
    let removed = store.prune(&blobs, &layers)?;
    println!("{reference}: removed, with {removed} unused blobs and layers");
    Ok(())
}

/// Signals received while a container runs, as a bit per signal number.
static PENDING_SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn record_signal(event: &EventInfo) {
    if event.content_type != event_types::PROCESS_CONTROL {
        return;
    }
    let signal = match event.content_data[0] as u32 {
        process_control::HANGUP => 1,
        process_control::INTERRUPT => 2,
        process_control::QUIT => 3,
        process_control::TERMINATE => 15,
        _ => return,
    };
    PENDING_SIGNALS.fetch_or(1 << signal, Ordering::Relaxed);
}

/// Forwards this process's interrupt, quit, hang-up and terminate signals
/// to a container's process group until dropped.
struct SignalProxy {
    done: Arc<AtomicBool>,
}

impl SignalProxy {
    fn start(id: String) -> Option<Self> {
        // SAFETY: the handler only sets an atomic and stays for the program.
        unsafe { register_event_handler(event_types::PROCESS_CONTROL, record_signal, false) }
            .ok()?;
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let pending = PENDING_SIGNALS.swap(0, Ordering::Relaxed);
                for signal in [1, 2, 3, 15] {
                    if pending & (1 << signal) != 0 {
                        let _ = client::request(&Request::Kill {
                            id: id.clone(),
                            signal,
                            group: true,
                            exec: None,
                        });
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        Some(Self { done })
    }
}

impl Drop for SignalProxy {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        let _ = unregister_event_handler(event_types::PROCESS_CONTROL);
    }
}

fn container_id() -> String {
    let mut random = [0u8; 6];
    let _ = getrandom::getrandom(&mut random);
    format!("scbox-{}", image::hex(&random))
}

fn run(
    store: &Store,
    reference: &Reference,
    name: Option<String>,
    detach: bool,
    tty: bool,
    volumes: &[String],
    publish: &[PortMapping],
    overrides: &image::Overrides,
    command: &[String],
) -> Result<ExitCode, String> {
    let record = match store.images()?.get(&reference.to_string()) {
        Some(record) => record.clone(),
        None => pull(store, reference)?,
    };
    let config = ImageConfig::parse(&store.read_blob(&record.config)?)?;
    let mut spec = image::runtime_config_with(&config, command, overrides)?;
    if let Some(process) = spec.process.as_mut() {
        process.terminal = tty;
    }
    // The image's layers, topmost first, as the overlay wants them.
    let image_layers: Vec<std::path::PathBuf> = config
        .rootfs
        .diff_ids
        .iter()
        .rev()
        .map(|diff_id| store.layer_path(diff_id))
        .collect();
    // A named volume is bound as its directory in the store.
    let mut named = Vec::new();
    let volumes = volumes
        .iter()
        .map(|volume| {
            let (source, rest) = volume.split_once(':').unwrap_or((volume, ""));
            if !volumes::is_named(source) {
                return oci::Mount::volume(volume);
            }
            let destination = rest.split(':').next().unwrap_or_default();
            if !destination.starts_with('/') {
                return Err(format!(
                    "volume destination {destination} is not an absolute path"
                ));
            }
            let path = volumes::prepare(store, source, &image_layers, destination)?;
            named.push(source.to_owned());
            oci::Mount::volume(&format!("{}:{rest}", path.display()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !named.is_empty() {
        spec.annotations
            .insert(String::from(VOLUMES_ANNOTATION), named.join(","));
    }
    let id = name.unwrap_or_else(container_id);
    // Containers run detached leave their layer behind until they are gone.
    if let Ok(Reply::List(states)) = client::request(&Request::List) {
        let live: Vec<String> = states.into_iter().map(|state| state.id).collect();
        if live.contains(&id) {
            return Err(format!("container {id} already exists"));
        }
        store.sweep_containers(&live);
    }
    let own = store.container_layer(&id)?;
    let view = VfsView::current().map_err(|_| "no current View")?;
    let open = |path: &std::path::Path| {
        view.open(path.to_str().ok_or("bad store path")?, 0)
            .map_err(|_| format!("cannot open {}", path.display()))
    };
    // The overlay wants the topmost layer first; images list the base first.
    let mut layers = vec![open(&own)?];
    for (path, diff_id) in image_layers.iter().zip(config.rootfs.diff_ids.iter().rev()) {
        layers.push(
            open(path)
                .map_err(|_| format!("layer {diff_id} is missing; pull {reference} again"))?,
        );
    }
    // The daemon takes each bind's source as a directory handle, in order.
    let binds = volumes
        .iter()
        .map(|volume| {
            let source = volume.source.as_deref().unwrap_or_default();
            view.open(source, 0)
                .map_err(|_| format!("cannot open {source}, the source of a volume"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    spec.mounts.extend(volumes);
    let creation = Creation {
        id: id.clone(),
        bundle: reference.to_string(),
        config: serde_json::to_string(&spec).map_err(|e| e.to_string())?,
        layers: layers.len(),
        publish: publish.to_vec(),
    };
    if detach {
        if let Err(error) = client::done(client::create(creation, &layers, &binds, false)) {
            let _ = std::fs::remove_dir_all(&own);
            return Err(error);
        }
        client::done(client::request(&Request::Start { id: id.clone() }))?;
        println!("{id}");
        return Ok(ExitCode::SUCCESS);
    }
    // As docker's run does without a terminal: signals for this process go
    // to the container while it runs in the foreground.
    let proxy = SignalProxy::start(id.clone());
    let reply = client::create(creation, &layers, &binds, true);
    drop(proxy);
    drop(layers);
    let _ = std::fs::remove_dir_all(&own);
    match reply? {
        Reply::Exited(status) => Ok(ExitCode::from(u8::try_from(status).unwrap_or(255))),
        Reply::Error(error) => Err(error),
        _ => Err(String::from("unexpected reply from scontainerd")),
    }
}

fn containers(json_lines: bool) -> Result<(), String> {
    let states = match client::request(&Request::List)? {
        Reply::List(states) => states,
        Reply::Error(error) => return Err(error),
        _ => return Err(String::from("unexpected reply from scontainerd")),
    };
    if json_lines {
        for state in states {
            let line = serde_json::to_string(&state).map_err(|error| error.to_string())?;
            println!("{line}");
        }
        return Ok(());
    }
    println!(
        "{:<24} {:<8} {:>8}  {:<32} PORTS",
        "ID", "STATUS", "PID", "IMAGE"
    );
    for state in states {
        let pid = state.pid.map_or(String::from("-"), |pid| pid.to_string());
        let ports = state
            .annotations
            .get(PORTS_ANNOTATION)
            .map_or("", String::as_str);
        println!(
            "{:<24} {:<8} {:>8}  {:<32} {}",
            state.id, state.status, pid, state.bundle, ports
        );
    }
    Ok(())
}

fn command(command: Command) -> Result<ExitCode, String> {
    match command {
        Command::Pull { image } => {
            pull(&Store::open()?, &Reference::parse(&image)?).map(|_| ExitCode::SUCCESS)
        }
        Command::Images { format } => {
            list(&Store::open()?, json(format.as_deref())?).map(|()| ExitCode::SUCCESS)
        }
        Command::Rmi { image } => {
            remove(&Store::open()?, &Reference::parse(&image)?).map(|()| ExitCode::SUCCESS)
        }
        Command::Run {
            detach,
            tty,
            interactive: _,
            name,
            volume,
            publish,
            env,
            workdir,
            entrypoint,
            image,
            command,
        } => {
            let publish = publish
                .iter()
                .map(|port| {
                    scbox_cli::Publish::parse(port).map(|port| PortMapping {
                        host_address: port.host_address,
                        host_port: port.host_port,
                        container_port: port.container_port,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let overrides = image::Overrides {
                env,
                workdir,
                entrypoint,
            };
            if detach && tty {
                return Err(String::from(
                    "a container with a terminal runs in the foreground only",
                ));
            }
            run(
                &Store::open()?,
                &Reference::parse(&image)?,
                name,
                detach,
                tty,
                &volume,
                &publish,
                &overrides,
                &command,
            )
        }
        Command::Ps { format } => containers(json(format.as_deref())?).map(|()| ExitCode::SUCCESS),
        Command::Exec {
            tty,
            interactive: _,
            env,
            workdir,
            id,
            command,
        } => {
            let execution = Execution {
                id,
                exec: format!("exec-{}", std::process::id()),
                args: command,
                env,
                cwd: workdir,
                terminal: tty,
            };
            match client::exec(execution)? {
                Reply::Exited(status) => Ok(ExitCode::from(u8::try_from(status).unwrap_or(255))),
                Reply::Error(error) => Err(error),
                _ => Err(String::from("unexpected reply from scontainerd")),
            }
        }
        Command::Stop { id } => client::done(client::request(&Request::Kill {
            id,
            signal: 15,
            group: false,
            exec: None,
        }))
        .map(|()| ExitCode::SUCCESS),
        Command::Rm { force, id } => {
            client::done(client::request(&Request::Delete { id, force }))?;
            if let (Ok(store), Ok(Reply::List(states))) =
                (Store::open(), client::request(&Request::List))
            {
                let live: Vec<String> = states.into_iter().map(|state| state.id).collect();
                store.sweep_containers(&live);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Volume { action } => volume(&Store::open()?, action).map(|()| ExitCode::SUCCESS),
    }
}

fn volume(store: &Store, action: VolumeAction) -> Result<(), String> {
    match action {
        VolumeAction::Create { name } => {
            volumes::check_name(&name)?;
            store.create_volume(&name, |_| Ok(()))?;
            println!("{name}");
        }
        VolumeAction::Ls { format } => {
            let json_lines = json(format.as_deref())?;
            if !json_lines {
                println!("VOLUME NAME");
            }
            for name in store.volumes()? {
                if json_lines {
                    let mountpoint = store.volume_path(&name);
                    let line = serde_json::json!({
                        "name": name,
                        "mountpoint": mountpoint.to_string_lossy(),
                    });
                    println!("{line}");
                } else {
                    println!("{name}");
                }
            }
        }
        VolumeAction::Rm { names } => {
            let states = match client::request(&Request::List)? {
                Reply::List(states) => states,
                Reply::Error(error) => return Err(error),
                _ => return Err(String::from("unexpected reply from scontainerd")),
            };
            let mut failed = false;
            for name in names {
                // As docker's, a volume stays while a container names it.
                let users: Vec<&str> = states
                    .iter()
                    .filter(|state| {
                        state
                            .annotations
                            .get(VOLUMES_ANNOTATION)
                            .is_some_and(|names| names.split(',').any(|used| used == name))
                    })
                    .map(|state| state.id.as_str())
                    .collect();
                let result = if users.is_empty() {
                    store.remove_volume(&name)
                } else {
                    Err(format!("volume {name} is in use by {}", users.join(", ")))
                };
                match result {
                    Ok(()) => println!("{name}"),
                    Err(error) => {
                        eprintln!("scbox: {error}");
                        failed = true;
                    }
                }
            }
            if failed {
                return Err(String::from("some volumes were not removed"));
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let starting = matches!(cli.command, Command::Run { .. } | Command::Exec { .. });
    match command(cli.command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("scbox: {error}");
            ExitCode::from(if starting { START_FAILED } else { 1 })
        }
    }
}
