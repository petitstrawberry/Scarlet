//! scbox's command line.
//!
//! The guest's scbox runs these commands. The macOS host's scbox reads them
//! with the same definition before passing them on, so it can act on options
//! that concern the host (`-v` with a Mac directory) and refuse what it cannot
//! do yet, and then hands the guest [`Command::to_args`].

use clap::{Parser, Subcommand};

pub mod link;

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "scbox",
    about = "Pull OCI images and run containers of them, as docker does"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Clone, Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// Pull an image into the store.
    Pull { image: String },
    /// List the images in the store.
    Images {
        /// `json`: one JSON object per image.
        #[arg(long)]
        format: Option<String>,
    },
    /// Remove an image, and the blobs and layers no other image uses.
    Rmi { image: String },
    /// Run a container of an image, pulling it first if needed.
    Run {
        /// Start the container and print its ID instead of waiting for it.
        #[arg(short, long)]
        detach: bool,
        /// Give the container a terminal of its own, bridged to this one.
        #[arg(short, long)]
        tty: bool,
        /// Keep standard input open (it always is; accepted as docker's).
        #[arg(short, long)]
        interactive: bool,
        /// The container's ID.
        #[arg(long)]
        name: Option<String>,
        /// Bind a directory into the container: SOURCE:DESTINATION[:ro|rw].
        #[arg(short, long = "volume")]
        volume: Vec<String>,
        /// Set an environment variable: NAME=VALUE.
        #[arg(short, long = "env")]
        env: Vec<String>,
        /// The working directory in the container.
        #[arg(short, long)]
        workdir: Option<String>,
        /// The program to run in place of the image's entrypoint ("" for none).
        #[arg(long)]
        entrypoint: Option<String>,
        image: String,
        /// The command to run in place of the image's.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// List the containers.
    Ps {
        /// `json`: one JSON object per container.
        #[arg(long)]
        format: Option<String>,
    },
    /// Stop a container (TERM).
    Stop { id: String },
    /// Delete a container.
    Rm {
        /// Kill it first if it is running.
        #[arg(short, long)]
        force: bool,
        id: String,
    },
}

impl Command {
    /// Arguments that parse back to this command.
    pub fn to_args(&self) -> Vec<String> {
        let words = |words: &[&str]| words.iter().map(|word| word.to_string()).collect();
        match self {
            Self::Pull { image } => words(&["pull", image]),
            Self::Images { format } => {
                let mut args = words(&["images"]);
                args.extend(format.iter().map(|format| format!("--format={format}")));
                args
            }
            Self::Rmi { image } => words(&["rmi", image]),
            Self::Run {
                detach,
                tty,
                interactive,
                name,
                volume,
                env,
                workdir,
                entrypoint,
                image,
                command,
            } => {
                let mut args: Vec<String> = words(&["run"]);
                for (set, flag) in [
                    (detach, "--detach"),
                    (tty, "--tty"),
                    (interactive, "--interactive"),
                ] {
                    if *set {
                        args.push(flag.to_string());
                    }
                }
                if let Some(name) = name {
                    args.push(format!("--name={name}"));
                }
                args.extend(volume.iter().map(|volume| format!("--volume={volume}")));
                args.extend(env.iter().map(|variable| format!("--env={variable}")));
                if let Some(workdir) = workdir {
                    args.push(format!("--workdir={workdir}"));
                }
                if let Some(entrypoint) = entrypoint {
                    args.push(format!("--entrypoint={entrypoint}"));
                }
                // The image cannot start with '-' as an option would; the
                // command after it is the container's, hyphens and all.
                args.push(image.clone());
                args.extend(command.iter().cloned());
                args
            }
            Self::Ps { format } => {
                let mut args = words(&["ps"]);
                args.extend(format.iter().map(|format| format!("--format={format}")));
                args
            }
            Self::Stop { id } => words(&["stop", id]),
            Self::Rm { force, id } => {
                let mut args = words(&["rm"]);
                if *force {
                    args.push(String::from("--force"));
                }
                args.push(id.clone());
                args
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Command {
        Cli::try_parse_from(std::iter::once("scbox").chain(args.iter().copied()))
            .unwrap()
            .command
    }

    #[test]
    fn commands_survive_being_turned_back_into_arguments() {
        let commands = [
            vec!["pull", "alpine"],
            vec!["images"],
            vec!["images", "--format", "json"],
            vec!["rmi", "alpine"],
            vec!["run", "alpine"],
            vec![
                "run",
                "-dit",
                "--name",
                "web",
                "-v",
                "/a:/b:ro",
                "-v/c:/d",
                "alpine",
                "sh",
                "-c",
                "echo -n hi",
            ],
            vec!["run", "--volume=/x:/y", "alpine", "--", "ls", "-l"],
            vec!["ps"],
            vec!["ps", "--format=json"],
            vec![
                "run",
                "-e",
                "A=1",
                "--env=B=2",
                "-w",
                "/w",
                "--entrypoint",
                "",
                "alpine",
                "ls",
            ],
            vec!["stop", "web"],
            vec!["rm", "-f", "web"],
        ];
        for args in commands {
            let command = parse(&args);
            let again: Vec<String> = command.to_args();
            let again: Vec<&str> = again.iter().map(String::as_str).collect();
            assert_eq!(parse(&again), command, "{args:?}");
        }
    }

    #[test]
    fn run_reads_clustered_flags_and_volumes() {
        let Command::Run {
            detach,
            tty,
            interactive,
            volume,
            image,
            command,
            ..
        } = parse(&["run", "-itv", "/src:/work", "alpine", "make", "-j4"])
        else {
            panic!("not run");
        };
        assert!(!detach && tty && interactive);
        assert_eq!(volume, ["/src:/work"]);
        assert_eq!(image, "alpine");
        assert_eq!(command, ["make", "-j4"]);
    }
}
