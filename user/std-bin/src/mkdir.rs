use std::env;
use std::fs;
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!("Usage: mkdir [-p] DIRECTORY...");
    ExitCode::from(1)
}

fn main() -> ExitCode {
    let mut parents = false;
    let mut paths = Vec::new();
    let mut options = true;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--" if options => options = false,
            "-p" | "--parents" if options => parents = true,
            "-h" | "--help" if options => {
                println!("Usage: mkdir [-p] DIRECTORY...");
                println!("Create each DIRECTORY. With -p, create missing parents too,");
                println!("and do not fail on directories that already exist.");
                return ExitCode::SUCCESS;
            }
            option if options && option.starts_with('-') && option != "-" => {
                eprintln!("mkdir: unknown option '{option}'");
                return usage();
            }
            _ => paths.push(arg),
        }
    }
    if paths.is_empty() {
        eprintln!("mkdir: missing operand");
        return usage();
    }

    let mut failed = false;
    for path in paths {
        let result = if parents {
            fs::create_dir_all(&path)
        } else {
            fs::create_dir(&path)
        };
        if let Err(err) = result {
            eprintln!("mkdir: cannot create directory '{path}': {err}");
            failed = true;
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
