#![no_std]
#![no_main]

extern crate scarlet_std as std;

use std::fs::{File, OpenOptions};
use std::handle::Handle;
use std::{
    format,
    ipc::{ProcessControl, send_process_control_to_group},
    print, println,
    string::String,
    task::{WAIT_NOHANG, WAIT_STOPPED, WaitStatus, execve, exit, fork, pipe, wait_child, waitpid},
    tty::{KeyboardMode, ReadPolicy, Terminal},
    vec::Vec,
};

// Interactive shell modules
mod history;
mod line_editor;
mod parser;

use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use parser::{Command, Pipeline, RedirectType};

/// The status of the last command, for `$?` and a bare `exit`.
static LAST_STATUS: AtomicI32 = AtomicI32::new(0);
/// Set by the interactive shell. Without it, as in POSIX sh, commands stay in
/// the shell's process group and the terminal's modes are left alone.
static JOB_CONTROL: AtomicBool = AtomicBool::new(false);

fn job_control() -> bool {
    JOB_CONTROL.load(Ordering::Relaxed)
}

/// The value of a parameter the parser expands.
fn variable(name: &str) -> Option<String> {
    match name {
        "?" => Some(format!("{}", LAST_STATUS.load(Ordering::Relaxed))),
        "$" => Some(format!("{}", std::task::getpid())),
        "0" => Some(String::from("sh")),
        _ => std::env::var(name),
    }
}

/// Parse and run one command line, recording its status for `$?`.
fn run_line(line: &str) -> i32 {
    let status = match parser::parse_pipeline(line, &variable) {
        Ok(pipeline) => execute_pipeline(&pipeline),
        Err(parser::ParseError::EmptyInput) => return LAST_STATUS.load(Ordering::Relaxed),
        Err(err) => {
            println!("sh: parse error: {:?}", err);
            2
        }
    };
    LAST_STATUS.store(status, Ordering::Relaxed);
    status
}

/// Background job information
#[derive(Debug, Clone)]
struct Job {
    job_id: usize,
    pid: i32,
    process_group_id: i32,
    command: String,
    is_running: bool,
}

const MAX_JOBS: usize = 16;

/// Global job list (static for simplicity, using fixed-size array to avoid heap allocation issues with fork)
static mut JOB_LIST_ARRAY: [Option<Job>; MAX_JOBS] = [const { None }; MAX_JOBS];
static mut NEXT_JOB_ID: usize = 1;

/// Initialize the job list
fn init_jobs() {
    // No initialization needed for array
}

/// Add a job to the job list
fn add_job(pid: i32, process_group_id: i32, command: String, is_running: bool) -> usize {
    // println!(
    //     "DEBUG: add_job called with pid={}, pgid={}, command={}",
    //     pid, process_group_id, command
    // );
    unsafe {
        let next_id_ptr = core::ptr::addr_of_mut!(NEXT_JOB_ID);
        let job_id = *next_id_ptr;
        *next_id_ptr += 1;
        // println!("DEBUG: job_id={}", job_id);

        let jobs_ptr = core::ptr::addr_of_mut!(JOB_LIST_ARRAY);
        // println!("DEBUG: Got JOB_LIST_ARRAY pointer: {:p}", jobs_ptr);

        // Find an empty slot
        for i in 0..MAX_JOBS {
            if (*jobs_ptr)[i].is_none() {
                // println!("DEBUG: Found empty slot at index {}", i);
                (*jobs_ptr)[i] = Some(Job {
                    job_id,
                    pid,
                    process_group_id,
                    command,
                    is_running,
                });
                // println!("DEBUG: Job added successfully at index {}", i);
                return job_id;
            }
        }

        // println!("DEBUG: No empty slot found, job list full!");
        job_id
    }
}

/// Remove completed jobs from the job list
fn cleanup_jobs() {
    unsafe {
        let jobs_ptr = core::ptr::addr_of_mut!(JOB_LIST_ARRAY);
        let mut has_completed = false;
        for i in 0..MAX_JOBS {
            if let Some(job) = &(*jobs_ptr)[i] {
                // Check if the process is still running using waitpid with WNOHANG (0x1)
                let (wait_pid, _status) = waitpid(job.pid, WAIT_NOHANG);
                if wait_pid == job.pid {
                    println!("\n[{}] Done: {}", job.job_id, job.command);
                    (*jobs_ptr)[i] = None; // Remove from list
                    has_completed = true;
                }
            }
        }
        // Print a newline after job completion messages to separate from prompt
        if has_completed {
            // This helps keep the prompt visible
        }
    }
}

/// Get all jobs
fn get_jobs() -> Vec<Job> {
    unsafe {
        let jobs_ptr = core::ptr::addr_of!(JOB_LIST_ARRAY);
        let mut result = Vec::new();
        for i in 0..MAX_JOBS {
            if let Some(job) = &(*jobs_ptr)[i] {
                result.push(job.clone());
            }
        }
        result
    }
}

/// Find executable in PATH environment variable
fn find_executable_in_path(program: &str) -> Option<String> {
    // A program containing '/' is a path. One that names nothing is not
    // found (127), as in other shells; one that exists but cannot run is
    // left for exec to report (126). A link may point into another
    // Environment's view, where exec resolves it.
    if program.contains('/') {
        let exists = std::fs::File::open(program).is_ok() || std::fs::read_link(program).is_ok();
        return exists.then(|| String::from(program));
    }

    // Get PATH environment variable
    match std::env::var("PATH") {
        Some(path_var) => {
            // Split PATH by ':' and search in each directory
            for path_dir in path_var.split(':') {
                if path_dir.is_empty() {
                    continue;
                }

                let full_path = if path_dir.ends_with('/') {
                    format!("{path_dir}{program}")
                } else {
                    format!("{path_dir}/{program}")
                };

                // A link may point into a different Environment view, where
                // exec will resolve its absolute target.
                if std::fs::File::open(&full_path).is_ok() || std::fs::read_link(&full_path).is_ok()
                {
                    return Some(full_path);
                }
            }
            None
        }
        None => {
            // No PATH set, try current directory
            let current_path = format!("./{program}");
            match std::fs::File::open(&current_path) {
                Ok(_) => Some(current_path),
                Err(_) => None,
            }
        }
    }
}

/// Execute a script file
/// Execute a shell script file
fn execute_script(script_path: &str) -> i32 {
    // Try to read the script file
    let script_content = match read_file(script_path) {
        Ok(content) => content,
        Err(_) => {
            // If we can't read as a script, try to execute as a binary
            println!("Cannot read as script, trying as binary...");
            let mut command = Command::new(String::from(script_path));
            command.args.push(String::from(script_path));
            return execute_single_command(&command, false);
        }
    };

    execute_script_content(&script_content)
}

/// Read a file and return its content as a string
fn read_file(file_path: &str) -> Result<String, i32> {
    match std::fs::File::open(file_path) {
        Ok(mut file) => {
            let mut content = String::new();
            let mut buffer = [0u8; 1024];

            loop {
                match file.read(&mut buffer) {
                    Ok(0) => break, // EOF
                    Ok(bytes_read) => {
                        // Convert bytes to string (assuming UTF-8)
                        if let Ok(text) = std::str::from_utf8(&buffer[..bytes_read]) {
                            content.push_str(text);
                        } else {
                            return Err(-1); // Invalid UTF-8
                        }
                    }
                    Err(_) => return Err(-1),
                }
            }

            Ok(content)
        }
        Err(_) => Err(-1),
    }
}

/// Execute script content line by line
fn execute_script_content(content: &str) -> i32 {
    // A blank line or a comment leaves `$?` as it was.
    for line in content.lines() {
        run_line(line);
    }
    LAST_STATUS.load(Ordering::Relaxed)
}

/// Restore TTY to canonical mode before executing external commands
fn restore_canonical_mode() {
    if !job_control() {
        return;
    }
    if let Ok(stdin_handle) = unsafe { Handle::from_raw(0) } {
        let terminal = Terminal::from_handle(&stdin_handle);
        let _ = terminal.set_nonblocking(false);
        let _ = terminal.set_canonical(true);
        let _ = terminal.set_echo(true);
        let _ = terminal.set_signal_chars_enabled(true);
        core::mem::forget(stdin_handle); // Don't close stdin
    }
}

/// Restore TTY to raw mode after external command finishes
fn restore_raw_mode() {
    if !job_control() {
        return;
    }
    if let Ok(stdin_handle) = unsafe { Handle::from_raw(0) } {
        let terminal = Terminal::from_handle(&stdin_handle);
        // Children can change the shared stream's O_NONBLOCK state. The
        // line editor requires a blocking read even when VMIN is restored.
        let _ = terminal.set_nonblocking(false);
        let _ = terminal.set_canonical(false);
        let _ = terminal.set_echo(false);
        let _ = terminal.set_signal_chars_enabled(false);
        let _ = terminal.set_keyboard_mode(KeyboardMode::Xlate);
        let _ = terminal.set_read_policy(ReadPolicy::new(1, 0));
        core::mem::forget(stdin_handle); // Don't close stdin
    }
}

fn set_foreground_group(task_group_id: usize) {
    if !job_control() {
        return;
    }
    if let Ok(stdin_handle) = unsafe { Handle::from_raw(0) } {
        let _ = Terminal::from_handle(&stdin_handle).set_foreground_group(task_group_id);
        core::mem::forget(stdin_handle);
    }
}

fn current_process_group_or_pid() -> usize {
    std::task::process_group_id(None).unwrap_or_else(|_| std::task::getpid()) as usize
}

fn make_child_process_group_leader() {
    if !job_control() {
        return;
    }
    let _ = std::task::set_process_group(None, None);
}

fn join_child_process_group(pid: i32, process_group_id: i32) {
    if !job_control() {
        return;
    }
    if pid > 0 && process_group_id > 0 {
        let _ = std::task::set_process_group(Some(pid as u32), Some(process_group_id as u32));
    }
}

/// Wait for the foreground child `pid` to exit or stop. Returns its status
/// as `$?` reports it, the low byte of an exit status or 128 plus the signal
/// that ended or stopped it, and whether it stopped.
fn wait_foreground(pid: i32) -> (i32, bool) {
    match wait_child(pid, WAIT_STOPPED).1 {
        Some(WaitStatus::Exited(status)) => (status & 0xff, false),
        Some(WaitStatus::Signaled(signal)) => (128 + i32::from(signal), false),
        Some(WaitStatus::Stopped(signal)) => (128 + i32::from(signal), true),
        None => (1, false),
    }
}

fn is_builtin_command(program: &str) -> bool {
    matches!(
        program,
        "exit" | "env" | "export" | "cd" | "unset" | "echo" | "source" | "." | "jobs" | "fg" | "bg"
    )
}

fn apply_child_redirects(cmd: &Command) -> Result<(), i32> {
    for (rtype, filename) in &cmd.redirects {
        match rtype {
            RedirectType::Input => match std::fs::File::open(filename.as_str()) {
                Ok(file) => {
                    if let Ok(stdin) = unsafe { Handle::from_raw(0) } {
                        let _ = stdin.close();
                    }
                    match file.into_handle().duplicate() {
                        Ok(new_h) => std::mem::forget(new_h),
                        Err(_) => return Err(1),
                    }
                }
                Err(_) => {
                    println!("sh: {}: Failed to open file", filename);
                    return Err(1);
                }
            },
            RedirectType::Output | RedirectType::Append => {
                let mut opts = OpenOptions::new();
                opts.write(true).create(true);
                if *rtype == RedirectType::Append {
                    opts.append(true);
                } else {
                    opts.truncate(true);
                }

                match opts.open(filename.as_str()) {
                    Ok(file) => {
                        if let Ok(stdout) = unsafe { Handle::from_raw(1) } {
                            let _ = stdout.close();
                        }
                        match file.into_handle().duplicate() {
                            Ok(new_h) => std::mem::forget(new_h),
                            Err(_) => return Err(1),
                        }
                    }
                    Err(_) => {
                        println!("sh: {}: Failed to open file", filename);
                        return Err(1);
                    }
                }
            }
        }
    }

    Ok(())
}

fn exec_command_in_current_process(cmd: &Command) -> ! {
    if let Err(code) = apply_child_redirects(cmd) {
        exit(code);
    }

    if is_builtin_command(&cmd.program) {
        if let Some(code) = handle_builtin_command(&cmd.program, &cmd.args) {
            exit(code);
        }
        exit(0);
    }

    let executable_path = match find_executable_in_path(&cmd.program) {
        Some(path) => path,
        None => {
            println!("sh: {}: command not found", cmd.program);
            exit(127);
        }
    };

    let arg_refs: Vec<&str> = cmd.args.iter().map(|s| s.as_str()).collect();
    let env_vars = std::env::vars();
    let env_strings: Vec<String> = env_vars
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let env_refs: Vec<&str> = env_strings.iter().map(|s| s.as_str()).collect();

    if execve(&executable_path, &arg_refs, &env_refs) != 0 {
        println!("sh: {}: execution failed", executable_path);
    }
    exit(126);
}

/// Execute a single command from the new Command struct
fn execute_single_command(cmd: &Command, is_background: bool) -> i32 {
    let program = &cmd.program;
    let args = &cmd.args;

    // Open the redirect targets before forking.
    let mut stdin_handle: Option<Handle> = None;
    let mut stdout_handle: Option<Handle> = None;

    for (rtype, filename) in &cmd.redirects {
        match rtype {
            RedirectType::Output => {
                let mut opts = OpenOptions::new();
                opts.write(true).create(true).truncate(true);
                match opts.open(filename.as_str()) {
                    Ok(f) => {
                        // println!("DEBUG: Opened {} for output redirection", filename);
                        stdout_handle = Some(f.into_handle());
                    }
                    Err(_) => {
                        println!("sh: {}: Failed to open file", filename);
                        return 1;
                    }
                }
            }
            RedirectType::Append => {
                let mut opts = OpenOptions::new();
                opts.write(true).create(true).append(true);
                match opts.open(filename.as_str()) {
                    Ok(f) => {
                        stdout_handle = Some(f.into_handle());
                    }
                    Err(_) => {
                        println!("sh: {}: Failed to open file", filename);
                        return 1;
                    }
                }
            }
            RedirectType::Input => match std::fs::File::open(filename.as_str()) {
                Ok(f) => {
                    stdin_handle = Some(f.into_handle());
                }
                Err(_) => {
                    println!("sh: {}: Failed to open file", filename);
                    return 1;
                }
            },
        }
    }

    // Check if it's a built-in command
    let is_builtin = is_builtin_command(program);

    // If builtin with no redirects, run directly
    if is_builtin && stdin_handle.is_none() && stdout_handle.is_none() {
        if let Some(code) = handle_builtin_command(program, args) {
            return code;
        }
        return 0;
    }

    // Locate executable
    let executable_path = if !is_builtin {
        match find_executable_in_path(program) {
            Some(path) => path,
            None => {
                println!("sh: {}: command not found", program);
                return 127;
            }
        }
    } else {
        String::new()
    };

    // Restore TTY to canonical mode before forking
    // This ensures child processes get line-buffered input
    restore_canonical_mode();

    match fork() {
        0 => {
            make_child_process_group_leader();

            // Child: apply redirects and execute
            // For stdin: close handle 0, then dup to get handle 0
            if let Some(h) = stdin_handle {
                // Close stdin (handle 0)
                if let Ok(h) = unsafe { Handle::from_raw(0) } {
                    let _ = h.close();
                }
                // Duplicate the input file handle - should get assigned to handle 0
                if let Ok(new_h) = h.duplicate() {
                    // If not handle 0, we have a problem, but continue anyway
                    // println!("DEBUG: Stdin redirect got handle {}", new_h.as_raw());
                    std::mem::forget(new_h);
                }
                std::mem::forget(h); // Don't close the original
            }
            // For stdout: close handle 1, then dup to get handle 1
            if let Some(h) = stdout_handle {
                // println!("DEBUG: Closing stdout and duplicating file");
                // Close stdout (handle 1)
                if let Ok(h) = unsafe { Handle::from_raw(1) } {
                    let _ = h.close();
                }
                // Duplicate the output file handle - should get assigned to handle 1
                match h.duplicate() {
                    Ok(new_h) => {
                        // println!("DEBUG: Stdout redirect got handle {}", new_h.as_raw());
                        std::mem::forget(new_h);
                    }
                    Err(_) => {
                        // println!("DEBUG: Failed to duplicate stdout handle!");
                    }
                }
                std::mem::forget(h); // Don't close the original
            }

            let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            let env_vars = std::env::vars();
            let env_strings: Vec<String> = env_vars
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            let env_refs: Vec<&str> = env_strings.iter().map(|s| s.as_str()).collect();

            if is_builtin && let Some(code) = handle_builtin_command(program, args) {
                exit(code);
            }

            if execve(&executable_path, &arg_refs, &env_refs) != 0 {
                println!("sh: {}: execution failed", executable_path);
            }
            exit(126);
        }
        -1 => {
            println!("sh: fork failed");
            1
        }
        pid => {
            join_child_process_group(pid, pid);
            // Parent: wait for child or add to job list if background
            if is_background {
                // println!("DEBUG: Parent process, about to add job");
                let cmd_str = cmd.args.join(" ");
                // println!("DEBUG: Command string created: {}", cmd_str);
                let job_id = add_job(pid, pid, cmd_str, true);
                println!("[{}] {} &", job_id, pid);
                // println!("DEBUG: Job added, about to restore raw mode");
                // Restore raw mode for shell after background job starts
                restore_raw_mode();
                // println!("DEBUG: Raw mode restored");
                // Return immediately to shell prompt
                0
            } else {
                // Set foreground group to child so Ctrl+C targets it
                set_foreground_group(pid as usize);
                let (status, stopped) = wait_foreground(pid);
                // Restore foreground group to shell
                set_foreground_group(current_process_group_or_pid());
                // Restore raw mode for shell after foreground command completes
                restore_raw_mode();
                if stopped {
                    let cmd_str = cmd.args.join(" ");
                    let job_id = add_job(pid, pid, cmd_str, false);
                    println!("[{}] Stopped {}", job_id, pid);
                }
                status
            }
        }
    }
}

/// Make `stream` the process's handle `slot` with `role`, replacing what was
/// there. Closing the slot first makes it the lowest free handle, which
/// duplication takes.
fn install_standard_stream(stream: &Handle, slot: i32, role: u32) -> bool {
    if let Ok(previous) = unsafe { Handle::from_raw(slot) } {
        let _ = previous.close();
    }
    match stream.duplicate() {
        Ok(installed) if installed.as_raw() == slot => {
            let ok = installed.set_role(role).is_ok();
            core::mem::forget(installed);
            ok
        }
        Ok(misplaced) => {
            let _ = misplaced.close();
            false
        }
        Err(_) => false,
    }
}

/// Execute a pipeline of commands
fn execute_pipeline(pipeline: &Pipeline) -> i32 {
    let num_commands = pipeline.commands.len();

    // Single command - no pipes needed
    if num_commands == 1 {
        let cmd = &pipeline.commands[0];

        // Check if it's a built-in command
        let is_builtin = is_builtin_command(&cmd.program);

        // Built-in commands cannot be run in background
        if is_builtin && pipeline.is_background {
            println!(
                "sh: {}: builtin command cannot be run in background",
                cmd.program
            );
            return 1;
        }

        let status = execute_single_command(&pipeline.commands[0], pipeline.is_background);
        return status;
    }

    // Multiple commands - set up pipes
    let mut pipes: Vec<(Handle, Handle)> = Vec::new();

    // Create pipes between consecutive commands
    for _ in 0..num_commands - 1 {
        match pipe() {
            Ok((read_end, write_end)) => {
                pipes.push((read_end, write_end));
            }
            Err(_) => {
                println!("sh: failed to create pipe");
                return 1;
            }
        }
    }

    let mut pids: Vec<i32> = Vec::new();

    // Restore TTY to canonical mode before forking pipeline
    restore_canonical_mode();

    // Fork and execute each command
    for (i, cmd) in pipeline.commands.iter().enumerate() {
        match fork() {
            0 => {
                // Child process
                if let Some(process_group_id) = pids.first().copied() {
                    if job_control() {
                        let _ = std::task::set_process_group(None, Some(process_group_id as u32));
                    }
                } else {
                    make_child_process_group_leader();
                }

                // The pipe ends become handles 0 and 1 themselves, not only by
                // role: a builtin writes to handle 1 without an exec.
                if i > 0 && !install_standard_stream(&pipes[i - 1].0, 0, 2) {
                    exit(1);
                }
                if i < num_commands - 1 && !install_standard_stream(&pipes[i].1, 1, 3) {
                    exit(1);
                }
                for (read_end, write_end) in core::mem::take(&mut pipes) {
                    let _ = read_end.close();
                    let _ = write_end.close();
                }

                exec_command_in_current_process(cmd);
            }
            -1 => {
                println!("sh: fork failed");
                // Clean up will happen automatically when pipes go out of scope
                return 1;
            }
            pid => {
                // Parent process
                let process_group_id = pids.first().copied().unwrap_or(pid);
                join_child_process_group(pid, process_group_id);
                pids.push(pid);
            }
        }
    }

    // Close all pipes in parent by taking ownership
    for (read_end, write_end) in pipes {
        let _ = read_end.close();
        let _ = write_end.close();
    }

    // If background, add to job list and return immediately
    if pipeline.is_background {
        // Build command string from pipeline
        let cmd_str = pipeline
            .commands
            .iter()
            .map(|c| c.args.join(" "))
            .collect::<Vec<_>>()
            .join(" | ");

        let job_id = add_job(pids[0], pids[0], cmd_str, true);
        println!("[{}] {} &", job_id, pids[0]);
        // Restore raw mode for shell after background job starts
        restore_raw_mode();
        // Return immediately to shell prompt
        return 0;
    }

    // Wait for all children
    let mut last_status = 0;
    let mut stopped = false;
    // Set foreground group to first child in pipeline
    set_foreground_group(pids[0] as usize);
    for pid in pids.iter().copied() {
        let (status, child_stopped) = wait_foreground(pid);
        last_status = status;
        stopped |= child_stopped;
    }
    // Restore foreground group to shell
    set_foreground_group(current_process_group_or_pid());

    // Restore raw mode for shell after pipeline completes
    restore_raw_mode();

    if stopped {
        let cmd_str = pipeline
            .commands
            .iter()
            .map(|c| c.args.join(" "))
            .collect::<Vec<_>>()
            .join(" | ");
        let job_id = add_job(pids[0], pids[0], cmd_str, false);
        println!("[{}] Stopped {}", job_id, pids[0]);
    }

    last_status
}

/// Interactive shell mode with line editing and history.
fn interactive_shell() -> i32 {
    JOB_CONTROL.store(true, Ordering::Relaxed);
    print_motd();
    println!("Scarlet Shell");

    // Initialize job list
    init_jobs();

    // Set shell as foreground group on the TTY
    let _ = std::task::set_process_group(None, None);
    set_foreground_group(current_process_group_or_pid());

    // Try to execute .shrc on startup
    execute_shrc();

    println!("Enter 'exit' to quit");

    // Initialize history
    let mut history = history::History::new(100);
    // HOME/.sh_history
    let history_file = match std::env::var("HOME") {
        Some(home) => format!("{}/.sh_history", home),
        None => String::from("/root/.sh_history"),
    };

    // Try to load history from file
    match history.load_from_file(&history_file) {
        Ok(_) => {
            // Successfully loaded history
        }
        Err(_) => {
            // No history file or failed to load, that's fine
        }
    }

    // Initialize line editor with raw mode enabled
    let prompt = std::env::var("PS1");
    let mut editor = line_editor::LineEditor::new(prompt.as_deref().unwrap_or("# "));
    if editor.set_raw_mode(true).is_err() {
        println!("Warning: Failed to enable raw mode, falling back to canonical mode");
    }

    let exit_status = loop {
        // Clean up completed background jobs before showing prompt
        cleanup_jobs();

        // Read a line with history support
        let input = match editor.read_line_with_history(&mut history) {
            Ok(line) => line,
            Err(line_editor::ReadLineError::Interrupted) => continue,
            Err(line_editor::ReadLineError::EndOfInput) => break 0,
            Err(line_editor::ReadLineError::Io(error)) => {
                println!("\nsh: stdin read failed: {}", error);
                break 1;
            }
        };

        let trimmed = input.trim();

        if trimmed.is_empty() {
            continue;
        }

        // Add to history
        history.add(input.clone());

        run_line(trimmed);

        // Save history after each command
        let _ = history.save_to_file(&history_file);
    };

    let _ = history.save_to_file(&history_file);
    exit_status
}

fn print_motd() {
    if !terminal_supports_motd() {
        return;
    }

    for path in ["/etc/motd"] {
        let Ok(mut file) = File::open(path) else {
            continue;
        };

        let mut bytes = Vec::new();
        let mut buffer = [0u8; 512];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read_len) => bytes.extend_from_slice(&buffer[..read_len]),
                Err(_) => return,
            }
        }

        if let Ok(text) = core::str::from_utf8(&bytes) {
            print!("{}", text);
        }
        return;
    }
}

fn terminal_supports_motd() -> bool {
    let Some(term) = std::env::var("TERM") else {
        return false;
    };
    term.contains("xterm") || term.contains("screen") || term.contains("tmux")
}

/// Handle built-in shell commands
fn handle_builtin_command(program: &str, args: &[String]) -> Option<i32> {
    match program {
        "jobs" => {
            // Display background jobs
            cleanup_jobs(); // Clean up completed jobs first
            let jobs = get_jobs();
            if jobs.is_empty() {
                // No jobs
            } else {
                for job in jobs {
                    let status = if job.is_running { "Running" } else { "Stopped" };
                    println!("[{}] {} {}", job.job_id, status, job.command);
                }
            }
            Some(0)
        }
        "fg" => {
            // Bring a background job to foreground
            cleanup_jobs();
            let job_id = if args.len() > 1 {
                match args[1].trim_start_matches('%').parse::<usize>() {
                    Ok(id) => id,
                    Err(_) => {
                        println!("fg: invalid job id");
                        return Some(1);
                    }
                }
            } else {
                // Get the most recent job
                let jobs = get_jobs();
                if jobs.is_empty() {
                    println!("fg: no current job");
                    return Some(1);
                }
                jobs.last().unwrap().job_id
            };

            // Find and wait for the job
            unsafe {
                let jobs_ptr = core::ptr::addr_of_mut!(JOB_LIST_ARRAY);
                for i in 0..MAX_JOBS {
                    if let Some(job) = &(*jobs_ptr)[i]
                        && job.job_id == job_id
                    {
                        let job_copy = job.clone();
                        (*jobs_ptr)[i] = None; // Remove from list
                        println!("{}", job_copy.command);
                        restore_canonical_mode();
                        set_foreground_group(job_copy.process_group_id as usize);
                        let _ = send_process_control_to_group(
                            Some(job_copy.process_group_id as u32),
                            ProcessControl::Continue,
                        );
                        let (status, stopped) = wait_foreground(job_copy.pid);
                        set_foreground_group(current_process_group_or_pid());
                        restore_raw_mode();
                        if stopped {
                            let job_id = add_job(
                                job_copy.pid,
                                job_copy.process_group_id,
                                job_copy.command,
                                false,
                            );
                            println!("[{}] Stopped {}", job_id, job_copy.pid);
                        }
                        return Some(status);
                    }
                }
                println!("fg: {}: no such job", job_id);
                Some(1)
            }
        }
        "bg" => {
            cleanup_jobs();
            let job_id = if args.len() > 1 {
                match args[1].trim_start_matches('%').parse::<usize>() {
                    Ok(id) => id,
                    Err(_) => {
                        println!("bg: invalid job id");
                        return Some(1);
                    }
                }
            } else {
                let jobs = get_jobs();
                if jobs.is_empty() {
                    println!("bg: no current job");
                    return Some(1);
                }
                jobs.last().unwrap().job_id
            };

            unsafe {
                let jobs_ptr = core::ptr::addr_of_mut!(JOB_LIST_ARRAY);
                for i in 0..MAX_JOBS {
                    if let Some(job) = &mut (*jobs_ptr)[i]
                        && job.job_id == job_id
                    {
                        let _ = send_process_control_to_group(
                            Some(job.process_group_id as u32),
                            ProcessControl::Continue,
                        );
                        job.is_running = true;
                        println!("[{}] {} &", job.job_id, job.command);
                        return Some(0);
                    }
                }
                println!("bg: {}: no such job", job_id);
                Some(1)
            }
        }
        "exit" => {
            let exit_code = match args.get(1) {
                Some(code) => code.parse::<i32>().unwrap_or(0),
                None => LAST_STATUS.load(Ordering::Relaxed),
            };
            exit(exit_code);
        }
        "env" => {
            // Display all environment variables
            let env_vars = std::env::vars();
            for (key, value) in env_vars {
                println!("{}={}", key, value);
            }
            Some(0)
        }
        "export" => {
            if args.len() < 2 {
                println!("export: usage: export NAME=VALUE");
                return Some(1);
            }

            let assignment = &args[1];
            if let Some(eq_pos) = assignment.find('=') {
                let name = &assignment[..eq_pos];
                let value = &assignment[eq_pos + 1..];

                // Validate variable name (basic check)
                if name.is_empty() {
                    println!("export: invalid variable name");
                    return Some(1);
                }

                // Set the environment variable
                std::env::set_var(name, value);
                Some(0)
            } else {
                // If no '=' is provided, show the variable if it exists
                let var_name = assignment;
                match std::env::var(var_name) {
                    Some(value) => {
                        println!("export {}={}", var_name, value);
                        Some(0)
                    }
                    None => {
                        println!("export: {}: variable not set", var_name);
                        Some(1)
                    }
                }
            }
        }
        "cd" => {
            // Change directory
            let target_dir = if args.len() >= 2 {
                &args[1]
            } else {
                // If no argument provided, go to home directory
                &match std::env::var("HOME") {
                    Some(home) => home,
                    None => {
                        println!("cd: HOME not set");
                        return Some(1);
                    }
                }
            };

            match std::fs::change_directory(target_dir) {
                Ok(()) => {
                    // Success - update PWD environment variable with kernel-resolved absolute path
                    match std::fs::get_cwd_path() {
                        Ok(resolved_path) => std::env::set_var("PWD", &resolved_path),
                        Err(_) => std::env::set_var("PWD", target_dir),
                    }
                    Some(0)
                }
                Err(_) => {
                    println!("cd: {}: No such file or directory", target_dir);
                    Some(1)
                }
            }
        }
        "unset" => {
            if args.len() < 2 {
                println!("unset: usage: unset NAME");
                return Some(1);
            }

            let var_name = &args[1];

            // Check if variable exists before unsetting
            match std::env::var(var_name) {
                Some(_) => {
                    std::env::remove_var(var_name);
                    println!("unset: removed {}", var_name);
                    Some(0)
                }
                None => {
                    println!("unset: {}: variable not set", var_name);
                    Some(1)
                }
            }
        }
        "echo" => {
            // Echo command - print arguments separated by spaces
            // Supports -n (no newline) and -e (interpret escapes)
            let mut no_newline = false;
            let mut interpret_escapes = false;
            let mut start_index = 1;

            // Parse options
            while start_index < args.len() {
                let arg = &args[start_index];
                if arg == "-n" {
                    no_newline = true;
                    start_index += 1;
                } else if arg == "-e" {
                    interpret_escapes = true;
                    start_index += 1;
                } else if arg == "-ne" || arg == "-en" {
                    no_newline = true;
                    interpret_escapes = true;
                    start_index += 1;
                } else if arg.starts_with('-') {
                    // Unknown option, stop parsing
                    break;
                } else {
                    // Not an option, stop parsing
                    break;
                }
            }

            if start_index < args.len() {
                let mut output = String::new();
                for (i, arg) in args[start_index..].iter().enumerate() {
                    if i > 0 {
                        output.push(' ');
                    }

                    if interpret_escapes {
                        output.push_str(&process_escape_sequences(arg));
                    } else {
                        output.push_str(arg);
                    }
                }

                if no_newline {
                    print!("{}", output);
                } else {
                    println!("{}", output);
                }
            } else {
                // No arguments to print
                if !no_newline {
                    println!();
                }
            }
            Some(0)
        }
        "source" | "." => {
            // Source a script file in the current shell context
            if args.len() < 2 {
                println!("source: usage: source FILENAME");
                return Some(1);
            }

            let script_path = &args[1];
            match read_file(script_path) {
                Ok(content) => {
                    let exit_code = execute_script_content(&content);
                    Some(exit_code)
                }
                Err(_) => {
                    println!("source: {}: file not found or cannot read", script_path);
                    Some(1)
                }
            }
        }
        _ => None, // Not a built-in command
    }
}

/// Execute .shrc file if it exists
fn execute_shrc() {
    let mut shrc_paths = Vec::new();

    // Add HOME/.shrc if HOME is set
    if let Some(home) = std::env::var("HOME") {
        shrc_paths.push(format!("{home}/.shrc"));
    }

    // Add standard paths
    shrc_paths.push(String::from("/.shrc"));
    shrc_paths.push(String::from("/etc/shrc"));
    shrc_paths.push(String::from("./.shrc"));

    for shrc_path in &shrc_paths {
        // Check if file exists by trying to open it
        match std::fs::File::open(shrc_path) {
            Ok(_) => {
                let exit_code = execute_script(shrc_path);
                if exit_code != 0 {
                    println!("Warning: {} exited with code {}", shrc_path, exit_code);
                }
                return; // Only execute the first found .shrc
            }
            Err(_) => continue,
        }
    }

    // No .shrc file found, which is normal
}

#[unsafe(no_mangle)]
fn main() -> i32 {
    let args = std::env::args_vec();

    // Check command line arguments
    if args.len() > 1 {
        // Non-interactive mode: execute script or command
        let script_or_command = &args[1];

        // Check for -c flag (execute command string)
        if args.len() > 2 && args[1] == "-c" {
            execute_script_content(&args[2])
        } else {
            // Execute script file
            execute_script(script_or_command)
        }
    } else {
        // Session launchers use a leading '-' in argv[0] for a login shell.
        // Ordinary subshells must keep their caller's working directory.
        if args.first().is_some_and(|name| name.starts_with('-')) {
            if let Some(home) = std::env::var("HOME") {
                if let Err(err) = std::fs::change_directory(&home) {
                    println!("sh: cannot change directory to '{}': {}", home, err);
                }
            }
        }
        interactive_shell()
    }
}

/// Process escape sequences in a string (for echo -e)
fn process_escape_sequences(input: &str) -> String {
    let mut result = String::new();
    let mut chars = input.chars();

    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next_char) = chars.next() {
                match next_char {
                    'n' => result.push('\n'),
                    't' => result.push('\t'),
                    'r' => result.push('\r'),
                    '\\' => result.push('\\'),
                    '0' => result.push('\0'),
                    'a' => result.push('\x07'), // Bell
                    'b' => result.push('\x08'), // Backspace
                    'f' => result.push('\x0C'), // Form feed
                    'v' => result.push('\x0B'), // Vertical tab
                    'e' => result.push('\x1B'), // Escape
                    _ => {
                        // Unknown escape sequence, treat as literal
                        result.push('\\');
                        result.push(next_char);
                    }
                }
            } else {
                // Backslash at end of string
                result.push('\\');
            }
        } else {
            result.push(c);
        }
    }

    result
}
