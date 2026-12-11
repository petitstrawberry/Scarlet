//! Shared stemd system-power protocol and command-line parsing.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    PowerOff,
    Reboot,
}

impl PowerAction {
    pub const fn command(self) -> u8 {
        match self {
            Self::PowerOff => 0x04,
            Self::Reboot => 0x09,
        }
    }
    pub fn from_command(command: u8) -> Option<Self> {
        match command {
            0x04 => Some(Self::PowerOff),
            0x09 => Some(Self::Reboot),
            _ => None,
        }
    }
    pub fn from_text(command: &str) -> Option<Self> {
        match command.trim() {
            "shutdown" => Some(Self::PowerOff),
            "reboot" => Some(Self::Reboot),
            _ => None,
        }
    }
    pub const fn response(self) -> &'static str {
        match self {
            Self::PowerOff => "OK: Shutting down\n",
            Self::Reboot => "OK: Rebooting\n",
        }
    }
}

/// A power request: the action, and for a power-off the status a platform
/// that carries one reports (hosted Scarlet exits with it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub action: PowerAction,
    pub status: u8,
}

impl Request {
    /// The command bytes: the action's, then a power-off's nonzero status.
    pub fn command(self) -> Vec<u8> {
        let mut command = vec![self.action.command()];
        if self.action == PowerAction::PowerOff && self.status != 0 {
            command.push(self.status);
        }
        command
    }

    /// Read the command bytes stemd received.
    pub fn from_command(command: &[u8]) -> Option<Self> {
        let action = PowerAction::from_command(*command.first()?)?;
        let status = match (action, command.get(1..)?) {
            (_, []) => 0,
            (PowerAction::PowerOff, [status]) => *status,
            _ => return None,
        };
        Some(Self { action, status })
    }
}

/// None requests help. Reject unknown/contradictory options before connecting.
pub fn parse_args(default: PowerAction, args: &[&str]) -> Result<Option<Request>, &'static str> {
    if args == ["--help"] {
        return Ok(None);
    }
    let mut action = default;
    let mut selected = false;
    let mut now = false;
    let mut status = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--status" if status.is_none() => {
                status = Some(
                    args.next()
                        .and_then(|value| value.parse::<u8>().ok())
                        .ok_or("--status takes a number from 0 to 255")?,
                );
            }
            "-r" | "--reboot" if !selected && !now => {
                action = PowerAction::Reboot;
                selected = true;
            }
            "-h" | "-P" | "--poweroff" if !selected && !now => {
                action = PowerAction::PowerOff;
                selected = true;
            }
            "now" if !now => now = true,
            _ => {
                return Err("expected [-r|--reboot|-P|--poweroff] [--status N] [now] or --help");
            }
        }
    }
    if status.is_some() && action == PowerAction::Reboot {
        return Err("--status goes with a power-off only");
    }
    Ok(Some(Request {
        action,
        status: status.unwrap_or(0),
    }))
}

#[cfg(target_os = "scarlet")]
pub fn request(request: Request) -> Result<(), std::string::String> {
    let action = request.action;
    use scarlet_os::socket::Socket;
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let mut socket = Socket::new().map_err(|e| format!("create stemd socket: {e:?}"))?;
    socket
        .connect("/tmp/stemd.sock")
        .map_err(|e| format!("connect to stemd: {e:?}"))?;
    socket
        .set_nonblocking(true)
        .map_err(|e| format!("configure stemd socket: {e:?}"))?;
    socket
        .write_all(&request.command())
        .map_err(|e| format!("send power request: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut response = [0u8; 256];
    let mut filled = 0;
    while filled < response.len() {
        match socket.read(&mut response[filled..]) {
            Ok(0) => return Err("stemd closed without acknowledging the power request".into()),
            Ok(count) => {
                filled += count;
                if response[..filled].contains(&b'\n') {
                    let reply = std::str::from_utf8(&response[..filled])
                        .map_err(|_| "invalid stemd reply")?;
                    return if reply == action.response() {
                        Ok(())
                    } else {
                        Err(reply.trim().into())
                    };
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(format!("read stemd reply: {error}")),
        }
        if Instant::now() >= deadline {
            return Err("stemd power request timed out".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err("stemd power reply is too long".into())
}

#[cfg(target_os = "scarlet")]
pub fn run_cli(default: PowerAction) -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match parse_args(default, &refs) {
        Ok(None) => {
            println!(
                "Usage: shutdown [-r|--reboot|-P|--poweroff] [--status N] [now]\n       reboot [now]"
            );
            std::process::ExitCode::SUCCESS
        }
        Ok(Some(power)) => match request(power) {
            Ok(()) => {
                print!("{}", power.action.response());
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("power request failed: {error}");
                std::process::ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protocol_keeps_shutdown_compatible_and_distinguishes_reboot() {
        assert_eq!(PowerAction::from_command(4), Some(PowerAction::PowerOff));
        assert_eq!(PowerAction::from_command(9), Some(PowerAction::Reboot));
        for action in [PowerAction::PowerOff, PowerAction::Reboot] {
            assert_eq!(PowerAction::from_command(action.command()), Some(action));
        }
        for command in [0, 1, 5, 6, 7, 8, 255] {
            assert_eq!(PowerAction::from_command(command), None);
        }
    }
    #[test]
    fn a_power_off_carries_its_status_and_old_commands_still_parse() {
        use PowerAction::*;
        for request in [
            Request {
                action: PowerOff,
                status: 0,
            },
            Request {
                action: PowerOff,
                status: 42,
            },
            Request {
                action: Reboot,
                status: 0,
            },
        ] {
            assert_eq!(Request::from_command(&request.command()), Some(request));
        }
        assert_eq!(
            Request {
                action: PowerOff,
                status: 0
            }
            .command(),
            [4]
        );
        assert_eq!(Request::from_command(&[9, 1]), None);
        assert_eq!(Request::from_command(&[4, 1, 2]), None);
        assert_eq!(Request::from_command(&[]), None);
    }
    #[test]
    fn cli_selects_explicit_action_and_rejects_ambiguous_requests() {
        use PowerAction::*;
        let plain = |action| Ok(Some(Request { action, status: 0 }));
        assert_eq!(parse_args(PowerOff, &[]), plain(PowerOff));
        assert_eq!(parse_args(Reboot, &[]), plain(Reboot));
        assert_eq!(parse_args(PowerOff, &["-r", "now"]), plain(Reboot));
        assert_eq!(parse_args(Reboot, &["-P", "now"]), plain(PowerOff));
        assert_eq!(parse_args(PowerOff, &["--help"]), Ok(None));
        assert_eq!(
            parse_args(PowerOff, &["--status", "3", "now"]),
            Ok(Some(Request {
                action: PowerOff,
                status: 3
            }))
        );
        for args in [
            vec!["--bad"],
            vec!["-r", "-P"],
            vec!["tomorrow"],
            vec!["now", "now"],
            vec!["--help", "now"],
            vec!["--status"],
            vec!["--status", "256"],
            vec!["--status", "1", "--status", "2"],
            vec!["-r", "--status", "1"],
            vec!["--status", "1", "-r"],
        ] {
            assert!(parse_args(PowerOff, &args).is_err());
        }
    }
    #[test]
    fn text_commands_do_not_treat_unrecognized_input_as_poweroff() {
        assert_eq!(
            PowerAction::from_text("reboot\n"),
            Some(PowerAction::Reboot)
        );
        assert_eq!(
            PowerAction::from_text("shutdown\n"),
            Some(PowerAction::PowerOff)
        );
        assert_eq!(PowerAction::from_text("shutdown tomorrow"), None);
    }
}
