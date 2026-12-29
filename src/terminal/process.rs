//! The shell of a terminal, and which command runs in it.

use std::collections::HashMap;
use std::path::Path;

use alacritty_terminal::tty::{Options, Shell};

use crate::remote_path;

/// How the shell of a project starts: in its folder here, or through ssh in
/// its folder on another machine.
pub fn options(project: &Path) -> Options {
    let mut env = HashMap::from([
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("COLORTERM".to_string(), "truecolor".to_string()),
        ("TERM_PROGRAM".to_string(), "pi-gpui".to_string()),
        (
            "TERM_PROGRAM_VERSION".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
    ]);
    // Finder starts apps without a language, and a shell without one does
    // not take anything but ASCII.
    let has_language = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    if cfg!(target_os = "macos") && !has_language {
        env.insert("LANG".to_string(), "en_US.UTF-8".to_string());
    }
    let (program, args) = match remote_path::split(project) {
        Some((host, folder)) => {
            let (program, args) = crate::machine::shell(host, &folder);
            let args = args
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            (program.to_string_lossy().into_owned(), args)
        }
        None => local_shell(),
    };
    Options {
        shell: Some(Shell::new(program, args)),
        working_directory: (!remote_path::is_remote(project)).then(|| project.to_path_buf()),
        drain_on_exit: true,
        env,
        #[cfg(target_os = "windows")]
        escape_args: true,
    }
}

#[cfg(unix)]
fn local_shell() -> (String, Vec<String>) {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| {
            let shell = if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/bash"
            };
            shell.to_string()
        });
    // A login shell on a Mac, as in Terminal.app: apps started from Finder
    // have none of what the profile sets up. A Linux desktop has it already.
    let args = if cfg!(target_os = "macos") {
        vec!["-l".to_string()]
    } else {
        Vec::new()
    };
    (shell, args)
}

#[cfg(target_os = "windows")]
fn local_shell() -> (String, Vec<String>) {
    let shell = crate::pi::find_on_path("pwsh").map_or_else(
        || "powershell.exe".to_string(),
        |path| path.to_string_lossy().into_owned(),
    );
    (shell, vec!["-NoLogo".to_string()])
}

/// The name of the shell for a tab: `zsh`.
pub fn shell_name() -> String {
    let (program, _) = local_shell();
    Path::new(&program)
        .file_stem()
        .map_or(program.clone(), |name| name.to_string_lossy().into_owned())
}

/// Looks at who has the keyboard in a terminal.
#[cfg(unix)]
#[derive(Clone)]
pub struct Probe {
    pub master: std::sync::Arc<std::fs::File>,
    pub shell: u32,
}

#[cfg(unix)]
impl Probe {
    /// The command line of what runs in the foreground, `None` at the prompt.
    pub fn command(&self) -> Option<String> {
        use std::os::fd::AsRawFd as _;
        // SAFETY: the descriptor stays open as long as `self`.
        let group = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if group <= 0 || group as u32 == self.shell {
            return None;
        }
        // The process that leads the group may be gone while others in it
        // still run (`true | sleep 9`).
        let command = arguments(group)
            .map(|all| title(&all))
            .or_else(|| name(group));
        Some(command.unwrap_or_else(|| "…".to_string()))
    }
}

/// Windows has no foreground process to ask for.
#[cfg(target_os = "windows")]
#[derive(Clone)]
pub struct Probe;

#[cfg(target_os = "windows")]
impl Probe {
    pub fn command(&self) -> Option<String> {
        None
    }
}

/// `/usr/bin/cargo`, `test` as `cargo test`.
#[cfg(unix)]
fn title(arguments: &[String]) -> String {
    let mut words = arguments.iter();
    let program = words.next().map_or("", |program| {
        // A login shell has a dash before its name.
        let program = program.trim_start_matches('-');
        program.rsplit('/').next().unwrap_or(program)
    });
    let line = std::iter::once(program).chain(words.map(String::as_str));
    crate::sessions::one_line(&line.collect::<Vec<_>>().join(" "), 60)
}

#[cfg(target_os = "macos")]
fn arguments(process: i32) -> Option<Vec<String>> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, process];
    let mut length: libc::size_t = 0;
    let mut read = |buffer: *mut libc::c_void, length: &mut libc::size_t| {
        // SAFETY: `buffer` is null (to ask for the length) or `length` long.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                name.len() as u32,
                buffer,
                length,
                std::ptr::null_mut(),
                0,
            )
        };
        (result == 0).then_some(())
    };
    read(std::ptr::null_mut(), &mut length)?;
    let mut bytes = vec![0u8; length];
    read(bytes.as_mut_ptr().cast(), &mut length)?;
    bytes.truncate(length);
    parse_arguments(&bytes)
}

/// For programs of another user (`top`, `sudo`), whose arguments are secret.
#[cfg(target_os = "macos")]
fn name(process: i32) -> Option<String> {
    // `struct proc_bsdshortinfo` of <sys/proc_info.h>, which libc lacks: four
    // numbers, then the name in 16 bytes.
    const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;
    const SIZE: usize = 64;
    let mut info = [0u32; SIZE / 4];
    // SAFETY: the buffer has the size of the struct and its alignment.
    let length = unsafe {
        libc::proc_pidinfo(
            process,
            PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            SIZE as libc::c_int,
        )
    };
    if length != SIZE as libc::c_int {
        return None;
    }
    let name: Vec<u8> = info[4..8]
        .iter()
        .flat_map(|part| part.to_ne_bytes())
        .take_while(|byte| *byte != 0)
        .collect();
    (!name.is_empty()).then(|| String::from_utf8_lossy(&name).into_owned())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn name(process: i32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{process}/comm")).ok()?;
    Some(name.trim().to_string())
}

/// The number of arguments, the path of the program, zeros, the arguments.
#[cfg(target_os = "macos")]
fn parse_arguments(bytes: &[u8]) -> Option<Vec<String>> {
    let (count, rest) = bytes.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let path_end = rest.iter().position(|byte| *byte == 0)?;
    let rest = &rest[path_end..];
    let start = rest.iter().position(|byte| *byte != 0)?;
    let arguments: Vec<String> = rest[start..]
        .split(|byte| *byte == 0)
        .take(count)
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
        .collect();
    (!arguments.is_empty()).then_some(arguments)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn arguments(process: i32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{process}/cmdline")).ok()?;
    let arguments: Vec<String> = bytes
        .split(|byte| *byte == 0)
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
        .collect();
    let used = arguments
        .iter()
        .rposition(|argument| !argument.is_empty())?;
    Some(arguments[..=used].to_vec())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_named_by_its_program_and_arguments() {
        let title =
            |words: &[&str]| title(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        assert_eq!(title(&["/usr/bin/cargo", "test"]), "cargo test");
        assert_eq!(title(&["-zsh"]), "zsh");
    }

    #[test]
    fn reads_the_arguments_of_a_process() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // Right after the fork it may still be this test.
        let read = (0..50).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            arguments(child.id() as i32).filter(|all| all.len() == 2)
        });
        let name = name(child.id() as i32);
        child.kill().ok();
        child.wait().ok();
        assert_eq!(name.as_deref(), Some("sleep"));
        assert_eq!(read, Some(vec!["/bin/sleep".to_string(), "30".to_string()]));
    }
}
