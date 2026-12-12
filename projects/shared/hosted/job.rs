//! Running one command as a hosted instance: passing it to the guest and
//! ending the host process with its status.

use std::{ffi::OsString, sync::Arc, sync::Mutex};

/// The kernel command line for a root on the hosted root device, with
/// `extra` words appended. A job (a command for stemd to run in place of a
/// login) goes to init as `init.job=`, its arguments NUL-separated and
/// hex-encoded so spaces and quotes survive the command line.
pub fn command_line(job: &[OsString], extra: &[&str]) -> Result<String, String> {
    let mut line = String::from("root=/dev/hostroot rootfstype=ext2 rootwait");
    for word in extra {
        line.push(' ');
        line.push_str(word);
    }
    if !job.is_empty() {
        let mut bytes = Vec::new();
        for (index, argument) in job.iter().enumerate() {
            let argument = argument
                .to_str()
                .ok_or("job arguments must be UTF-8")?
                .as_bytes();
            if argument.contains(&0) {
                return Err("job arguments cannot contain NUL".into());
            }
            if index != 0 {
                bytes.push(0);
            }
            bytes.extend_from_slice(argument);
        }
        line.push_str(" init.job=");
        for byte in bytes {
            line.push_str(&format!("{byte:02x}"));
        }
    }
    Ok(line)
}

/// Powering off ends this process, with the status the guest gave, once the
/// disk images' writes are durable and the host terminal has its own
/// settings back. A guest cannot restart it.
struct HostedPower {
    restore_terminal: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    disks: Vec<std::fs::File>,
}

impl scarlet::system_power::Controller for HostedPower {
    fn name(&self) -> &'static str {
        "hosted process exit"
    }

    fn transition(
        &self,
        action: scarlet::system_power::Action,
    ) -> scarlet::system_power::PowerResult {
        if action != scarlet::system_power::Action::PowerOff {
            return Err("hosted Scarlet cannot restart; power off and start it again");
        }
        for disk in &self.disks {
            if let Err(error) = disk.sync_all() {
                eprintln!("scarlet: cannot synchronize a disk image: {error}");
            }
        }
        if let Some(restore) = self
            .restore_terminal
            .lock()
            .ok()
            .and_then(|mut restore| restore.take())
        {
            restore();
        }
        std::process::exit(i32::from(scarlet::system_power::exit_status()))
    }
}

/// Make powering off end this process. It first synchronizes `disks`, the
/// disk images, and `restore_terminal` gives the host terminal its settings
/// back.
pub fn register_power(restore_terminal: Box<dyn FnOnce() + Send>, disks: Vec<std::fs::File>) {
    let power = Arc::new(HostedPower {
        restore_terminal: Mutex::new(Some(restore_terminal)),
        disks,
    });
    if let Err(error) = scarlet::system_power::register(power) {
        eprintln!("scarlet: power control: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_survives_spaces_and_quotes_hex_encoded() {
        let job: Vec<OsString> = ["sh", "-c", "echo 'a b'; exit 3"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let line = command_line(&job, &["init.console=/dev/null"]).unwrap();
        let encoded = line.split_once(" init.job=").unwrap().1;
        assert!(line.contains(" init.console=/dev/null"));
        assert!(!encoded.contains(' '));
        let bytes: Vec<u8> = (0..encoded.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&encoded[i..i + 2], 16).unwrap())
            .collect();
        assert_eq!(bytes, b"sh\0-c\0echo 'a b'; exit 3");
        assert_eq!(
            command_line(&[], &[]).unwrap(),
            "root=/dev/hostroot rootfstype=ext2 rootwait"
        );
        assert!(command_line(&[OsString::from("a\0b")], &[]).is_err());
    }
}
