//! Small settings persistence helpers, also tested against host-only temporary fixtures.
use std::fs;
use std::io::Write;

/// The destination remains intact if writing, flushing, or replacement fails.
pub fn atomic_write(path: &str, staging: &str, content: &[u8]) -> Result<(), &'static str> {
    let result = (|| {
        let mut file =
            fs::File::create(staging).map_err(|_| "could not create temporary config")?;
        file.write_all(content)
            .map_err(|_| "could not write temporary config")?;
        file.flush()
            .map_err(|_| "could not flush temporary config")?;
        drop(file);
        fs::rename(staging, path).map_err(|_| "could not replace config")
    })();
    if result.is_err() {
        let _ = fs::remove_file(staging);
    }
    result
}

/// Decides when to save. Settled edits and explicit retries are saved, one at a
/// time. A failed value is not retried until a new edit or an explicit retry.
pub struct Autosave<T> {
    /// The value that was last saved, or that the running save writes.
    pub attempted: Option<T>,
    saving: bool,
    settled: bool,
    retry: bool,
}

impl<T: Clone + PartialEq> Autosave<T> {
    pub const fn new() -> Self {
        Self {
            attempted: None,
            saving: false,
            settled: false,
            retry: false,
        }
    }

    /// The value is being edited, so it is not saved until it settles again.
    pub fn edited(&mut self) {
        self.settled = false;
    }

    /// No edit has followed for a while. Returns the value to save now.
    pub fn settled(&mut self, current: T) -> Option<T> {
        self.settled = true;
        self.next(current)
    }

    /// Save even an unchanged value. Returns the value to save now.
    pub fn retry(&mut self, current: T) -> Option<T> {
        self.retry = true;
        self.next(current)
    }

    /// The running save has ended. Returns the value to save next.
    pub fn finished(&mut self, current: T) -> Option<T> {
        self.saving = false;
        self.next(current)
    }

    fn next(&mut self, current: T) -> Option<T> {
        if self.saving {
            return None;
        }
        let edited = self.settled && self.attempted.as_ref() != Some(&current);
        self.settled = false;
        if !core::mem::take(&mut self.retry) && !edited {
            return None;
        }
        self.saving = true;
        self.attempted = Some(current.clone());
        Some(current)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PickerResponse {
    pub request_id: std::string::String,
    pub accepted: bool,
    pub path: std::string::String,
}

/// The open file picker, from asking for it until its response.
pub struct PickerRequest {
    pending: bool,
    id: Option<std::string::String>,
    /// Files can send the response before its request id is known here.
    early: std::vec::Vec<PickerResponse>,
}

impl PickerRequest {
    pub const fn new() -> Self {
        Self {
            pending: false,
            id: None,
            early: std::vec::Vec::new(),
        }
    }

    /// Returns `false` if a picker is already requested or open.
    pub fn begin(&mut self) -> bool {
        !core::mem::replace(&mut self.pending, true)
    }

    /// Returns the response if it has already arrived.
    pub fn opened(&mut self, request_id: std::string::String) -> Option<PickerResponse> {
        self.id = Some(request_id);
        core::mem::take(&mut self.early)
            .into_iter()
            .find_map(|response| self.respond(response))
    }

    /// Returns the response if it answers the open picker.
    pub fn respond(&mut self, response: PickerResponse) -> Option<PickerResponse> {
        if self.id.as_ref() == Some(&response.request_id) {
            self.cancel();
            return Some(response);
        }
        if self.id.is_none() && self.pending {
            self.early.push(response);
        }
        None
    }

    pub fn cancel(&mut self) {
        *self = Self::new();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TimezoneCommitError {
    Unchanged,
    AppliedWithoutName,
}

/// Both files have already been staged. Never unlink the working localtime first.
pub fn commit_timezone(
    localtime: &str,
    localtime_staging: &str,
    timezone: &str,
    timezone_staging: &str,
    mut rename: impl FnMut(&str, &str) -> bool,
) -> Result<(), TimezoneCommitError> {
    if !rename(localtime_staging, localtime) {
        return Err(TimezoneCommitError::Unchanged);
    }
    if !rename(timezone_staging, timezone) {
        return Err(TimezoneCommitError::AppliedWithoutName);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn autosave(initial: i32) -> Autosave<i32> {
        let mut save = Autosave::new();
        save.attempted = Some(initial);
        save
    }

    #[test]
    fn autosave_does_not_repeat_failed_attempts() {
        let mut save = autosave(0);
        save.edited();
        assert_eq!(save.settled(2), Some(2));
        assert_eq!(save.finished(2), None);
        for _ in 0..20 {
            assert_eq!(save.settled(2), None);
        }
        assert_eq!(save.retry(2), Some(2));
        assert_eq!(save.finished(2), None);
    }

    #[test]
    fn autosave_cancels_edits_reverted_before_save() {
        let mut save = autosave(1);
        save.edited();
        for _ in 0..5 {
            assert_eq!(save.settled(1), None);
        }
    }

    #[test]
    fn autosave_coalesces_edits_made_during_a_save() {
        let mut save = autosave(0);
        assert_eq!(save.settled(1), Some(1));
        assert_eq!(save.settled(2), None);
        assert_eq!(save.settled(3), None);
        assert_eq!(save.finished(3), Some(3));
        // An edit that has not settled when the save ends has to wait.
        assert_eq!(save.settled(4), None);
        save.edited();
        assert_eq!(save.finished(5), None);
        assert_eq!(save.settled(5), Some(5));
        // An edit reverted to the value being saved needs no other save.
        assert_eq!(save.settled(6), None);
        assert_eq!(save.settled(5), None);
        assert_eq!(save.finished(5), None);
    }

    #[test]
    fn autosave_keeps_a_retry_made_during_a_save() {
        let mut save = autosave(0);
        assert_eq!(save.retry(0), Some(0));
        assert_eq!(save.retry(0), None);
        save.edited();
        assert_eq!(save.finished(0), Some(0));
        assert_eq!(save.finished(0), None);
    }

    fn response(request_id: &str) -> PickerResponse {
        PickerResponse {
            request_id: request_id.to_owned(),
            accepted: true,
            path: format!("/{request_id}.jpg"),
        }
    }

    #[test]
    fn picker_response_is_applied_once_to_the_open_request() {
        let mut picker = PickerRequest::new();
        assert_eq!(picker.respond(response("a")), None);
        assert!(picker.begin());
        assert!(!picker.begin());
        // The response from before the request was not kept.
        assert_eq!(picker.opened("a".to_owned()), None);
        assert_eq!(picker.respond(response("b")), None);
        assert!(!picker.begin());
        assert_eq!(picker.respond(response("a")), Some(response("a")));
        assert_eq!(picker.respond(response("a")), None);
        assert!(picker.begin());
    }

    #[test]
    fn picker_response_before_its_request_id_is_kept() {
        let mut picker = PickerRequest::new();
        assert!(picker.begin());
        assert_eq!(picker.respond(response("other")), None);
        assert_eq!(picker.respond(response("a")), None);
        assert_eq!(picker.opened("a".to_owned()), Some(response("a")));

        assert!(picker.begin());
        assert_eq!(picker.respond(response("b")), None);
        picker.cancel();
        assert!(picker.begin());
        assert_eq!(picker.opened("b".to_owned()), None);
    }

    #[test]
    fn timezone_commit_reports_which_part_was_applied() {
        let mut calls = std::vec::Vec::new();
        let result = commit_timezone(
            "localtime",
            "localtime.tmp",
            "timezone",
            "timezone.tmp",
            |a, b| {
                calls.push((a.to_owned(), b.to_owned()));
                false
            },
        );
        assert_eq!(result, Err(TimezoneCommitError::Unchanged));
        assert_eq!(calls.len(), 1);
        let mut calls = 0;
        let result = commit_timezone(
            "localtime",
            "localtime.tmp",
            "timezone",
            "timezone.tmp",
            |_, _| {
                calls += 1;
                calls == 1
            },
        );
        assert_eq!(result, Err(TimezoneCommitError::AppliedWithoutName));
        assert_eq!(commit_timezone("a", "b", "c", "d", |_, _| true), Ok(()));
    }

    #[test]
    fn atomic_save_replaces_complete_contents_and_preserves_destination_on_failure() {
        let root = std::env::temp_dir().join(format!("scarlet-settings-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("config");
        let staging = root.join("config.tmp");
        std::fs::write(&dest, "old").unwrap();
        atomic_write(
            dest.to_str().unwrap(),
            staging.to_str().unwrap(),
            b"complete new data",
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"complete new data");
        assert!(!staging.exists());
        assert!(
            atomic_write(
                dest.to_str().unwrap(),
                root.join("missing/tmp").to_str().unwrap(),
                b"bad"
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"complete new data");
        let directory = root.join("directory");
        std::fs::create_dir(&directory).unwrap();
        assert!(
            atomic_write(
                directory.to_str().unwrap(),
                staging.to_str().unwrap(),
                b"bad"
            )
            .is_err()
        );
        assert!(directory.is_dir());
        assert!(!staging.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// Read an os-release assignment as data; never evaluate shell expressions.
pub fn release_value(content: &str, key: &str) -> Option<std::string::String> {
    for line in content.lines() {
        let Some((name, value)) = line.trim().split_once('=') else {
            continue;
        };
        if name != key {
            continue;
        }
        let value = value.trim();
        let value = if value.starts_with('"') {
            value.strip_prefix('"')?.strip_suffix('"')?
        } else if value.starts_with('\'') {
            value.strip_prefix('\'')?.strip_suffix('\'')?
        } else {
            value
        };
        if value.is_empty() {
            return None;
        }
        let mut decoded = std::string::String::new();
        let mut characters = value.chars();
        while let Some(character) = characters.next() {
            if character == '\\' {
                let escaped = characters.next()?;
                if !matches!(escaped, '\\' | '"' | '$' | '`') {
                    decoded.push('\\');
                }
                decoded.push(escaped);
            } else {
                decoded.push(character);
            }
        }
        return Some(decoded);
    }
    None
}

#[cfg(test)]
mod release_tests {
    use super::release_value;
    #[test]
    fn release_metadata_is_decoded_without_evaluating_shell_syntax() {
        let content = "NAME=Scarlet\nPRETTY_NAME=\"Scarlet \\\"Akane\\\"\"\nVERSION_ID='1.2'\nBUG_REPORT_URL=$(echo secret)\n";
        assert_eq!(release_value(content, "NAME").as_deref(), Some("Scarlet"));
        assert_eq!(
            release_value(content, "PRETTY_NAME").as_deref(),
            Some("Scarlet \"Akane\"")
        );
        assert_eq!(release_value(content, "VERSION_ID").as_deref(), Some("1.2"));
        assert_eq!(
            release_value(content, "BUG_REPORT_URL").as_deref(),
            Some("$(echo secret)")
        );
        assert_eq!(release_value("NAME=\"unterminated", "NAME"), None);
        assert_eq!(release_value("NAME=", "NAME"), None);
    }
}
