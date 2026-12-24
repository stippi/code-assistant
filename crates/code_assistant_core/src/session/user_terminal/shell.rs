//! Starting the user's shell with the integration hooks that report each
//! command (see [`super::integration`] for the markers they print).
//!
//! The user's own configuration loads as in any terminal; the hooks are
//! added after it:
//!
//! - **zsh**: `ZDOTDIR` points at a directory of wrapper dotfiles. Each one
//!   sources the user's file of the same name (from their own `ZDOTDIR`,
//!   which their `.zshenv` may set, or `$HOME`); `.zshrc` then installs the
//!   hooks, and `.zlogin`, the last file a login shell reads, gives
//!   `ZDOTDIR` back.
//! - **bash**: `--rcfile` names a file that reads the login files bash
//!   would (`/etc/profile`, then the first of `~/.bash_profile`,
//!   `~/.bash_login`, `~/.profile`) and installs the hooks.
//! - Any other shell starts as a login shell without hooks: the terminal
//!   works, but its commands are not reported.

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

/// The hooks, shared by both shells' scripts as far as the syntax allows.
/// `__ca_escape` puts the escaped text of `$1` into `REPLY` (no subshell).
const ZSH_HOOKS: &str = r#"
if [[ -z "$__code_assistant_hooks" ]]; then
  __code_assistant_hooks=1
  __ca_escape() {
    local s="$1"
    s="${s//\\/\\\\}"
    s="${s//$'\n'/\\n}"
    s="${s//$'\r'/\\r}"
    s="${s//$'\a'/\\a}"
    s="${s//$'\e'/\\e}"
    REPLY="$s"
  }
  __ca_ran=0
  __ca_precmd() {
    local ec=$?
    if (( __ca_ran )); then
      builtin printf '\e]133;D;%s\a' "$ec"
      __ca_ran=0
    fi
    __ca_escape "$PWD"
    builtin printf '\e]633;P;Cwd=%s\a\e]133;A\a' "$REPLY"
  }
  __ca_preexec() {
    __ca_escape "$1"
    builtin printf '\e]633;E;%s\a\e]133;C\a' "$REPLY"
    __ca_ran=1
  }
  # First, so it sees the command's exit status.
  precmd_functions=(__ca_precmd $precmd_functions)
  preexec_functions+=(__ca_preexec)
fi
"#;

const BASH_HOOKS: &str = r#"
if [ -z "$__code_assistant_hooks" ]; then
  __code_assistant_hooks=1
  __ca_escape() {
    local s="$1"
    s="${s//\\/\\\\}"
    s="${s//$'\n'/\\n}"
    s="${s//$'\r'/\\r}"
    s="${s//$'\a'/\\a}"
    s="${s//$'\e'/\\e}"
    REPLY="$s"
  }
  __ca_ran=0
  __ca_at_prompt=0
  __ca_precmd() {
    local ec=$?
    if [ "$__ca_ran" = 1 ]; then
      builtin printf '\e]133;D;%s\a' "$ec"
      __ca_ran=0
    fi
    __ca_escape "$PWD"
    builtin printf '\e]633;P;Cwd=%s\a\e]133;A\a' "$REPLY"
  }
  # The DEBUG trap runs before every simple command; only the first one
  # after a prompt is the user's command line.
  __ca_preexec() {
    [ "$__ca_at_prompt" = 1 ] || return
    __ca_at_prompt=0
    local line
    line="$(HISTTIMEFORMAT= builtin history 1)"
    if [[ "$line" =~ ^[[:space:]]*[0-9]+[*]?[[:space:]]+(.*)$ ]]; then
      line="${BASH_REMATCH[1]}"
    else
      line="$BASH_COMMAND"
    fi
    __ca_escape "$line"
    builtin printf '\e]633;E;%s\a\e]133;C\a' "$REPLY"
    __ca_ran=1
  }
  # `__ca_precmd` runs first, so it sees the command's exit status, and
  # `__ca_at_prompt=1` last: anything run in between is part of the prompt,
  # not the user's command line. Bash 5.1 and later run every element of a
  # PROMPT_COMMAND array (profile scripts, such as systemd's, append to it),
  # older versions only the first.
  if [[ "$(builtin declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]] &&
    (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
    __ca_prompt_commands=(__ca_precmd)
    for __ca_prompt_command in "${PROMPT_COMMAND[@]}"; do
      [ -n "$__ca_prompt_command" ] && __ca_prompt_commands+=("$__ca_prompt_command")
    done
    __ca_prompt_commands+=('__ca_at_prompt=1')
    PROMPT_COMMAND=("${__ca_prompt_commands[@]}")
    unset __ca_prompt_commands
  else
    # One line each: the existing commands may end in `;`, `&` or a blank.
    __ca_prompt_command="${PROMPT_COMMAND:+$PROMPT_COMMAND$'\n'}"
    PROMPT_COMMAND="__ca_precmd"$'\n'"$__ca_prompt_command"'__ca_at_prompt=1'
  fi
  unset __ca_prompt_command
  trap '__ca_preexec' DEBUG
fi
"#;

/// Which integration a shell gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Zsh,
    Bash,
    Other,
}

impl ShellKind {
    pub fn of(program: &str) -> Self {
        let name = Path::new(program)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(program)
            .trim_start_matches('-');
        match name {
            "zsh" => Self::Zsh,
            "bash" => Self::Bash,
            _ => Self::Other,
        }
    }
}

/// How to start the shell.
pub struct ShellLaunch {
    pub program: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub kind: ShellKind,
    /// The directory with the integration scripts; must live as long as the
    /// shell may read them (they are read at startup only, but a nested
    /// `exec zsh` reads them again).
    pub scripts: Option<tempfile::TempDir>,
}

/// The user's shell: `$SHELL` of their login environment.
pub fn user_shell() -> String {
    process_env::environment()
        .var("SHELL")
        .and_then(|shell| shell.into_string().ok())
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh".to_string()
            } else {
                "/bin/bash".to_string()
            }
        })
}

/// Prepare starting `program` with the integration.
pub fn launch(program: &str) -> Result<ShellLaunch> {
    let kind = ShellKind::of(program);
    let mut env = vec![("TERM_PROGRAM".to_string(), "code-assistant".to_string())];
    let (argv, scripts) = match kind {
        ShellKind::Zsh => {
            let dir = scripts_dir()?;
            write_zsh_scripts(dir.path())?;
            let user_zdotdir = process_env::environment()
                .var("ZDOTDIR")
                .and_then(|dir| dir.into_string().ok())
                .unwrap_or_default();
            env.push(("CODE_ASSISTANT_USER_ZDOTDIR".into(), user_zdotdir));
            env.push(("ZDOTDIR".into(), path_string(dir.path())));
            (vec![program.to_string(), "-l".into()], Some(dir))
        }
        ShellKind::Bash => {
            let dir = scripts_dir()?;
            let rcfile = dir.path().join("bashrc");
            std::fs::write(&rcfile, bash_rcfile()).context("Failed to write the bash rcfile")?;
            (
                vec![
                    program.to_string(),
                    "--rcfile".into(),
                    path_string(&rcfile),
                    "-i".into(),
                ],
                Some(dir),
            )
        }
        ShellKind::Other => (vec![program.to_string(), "-l".into()], None),
    };
    Ok(ShellLaunch {
        program: program.to_string(),
        argv,
        env,
        kind,
        scripts,
    })
}

fn scripts_dir() -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("code-assistant-shell-")
        .tempdir()
        .context("Failed to create the shell integration directory")
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Source the user's `name` from their ZDOTDIR, then point ZDOTDIR back at
/// the wrappers (unless `last`, which leaves it at the user's).
fn zsh_wrapper(name: &str, after: &str, last: bool) -> String {
    let restore = if last {
        // Nothing of ours is read any more: give ZDOTDIR back, as it was.
        "if [[ -n \"$__ca_user_zdotdir\" && \"$__ca_user_zdotdir\" != \"$HOME\" ]]; then\n  \
           ZDOTDIR=\"$__ca_user_zdotdir\"\n\
         elif [[ -n \"$CODE_ASSISTANT_USER_ZDOTDIR\" ]]; then\n  \
           ZDOTDIR=\"$CODE_ASSISTANT_USER_ZDOTDIR\"\n\
         else\n  \
           unset ZDOTDIR\n\
         fi\n\
         unset __ca_user_zdotdir __ca_integration_dir CODE_ASSISTANT_USER_ZDOTDIR\n"
            .to_string()
    } else {
        "__ca_user_zdotdir=\"$ZDOTDIR\"\nZDOTDIR=\"$__ca_integration_dir\"\n".to_string()
    };
    format!(
        "# code-assistant shell integration: load the user's {name}\n\
         ZDOTDIR=\"$__ca_user_zdotdir\"\n\
         [[ -f \"$ZDOTDIR/{name}\" ]] && builtin source \"$ZDOTDIR/{name}\"\n\
         {after}{restore}"
    )
}

fn write_zsh_scripts(dir: &Path) -> Result<()> {
    let zshenv = "# code-assistant shell integration: load the user's .zshenv\n\
         __ca_integration_dir=\"$ZDOTDIR\"\n\
         ZDOTDIR=\"${CODE_ASSISTANT_USER_ZDOTDIR:-$HOME}\"\n\
         [[ -f \"$ZDOTDIR/.zshenv\" ]] && builtin source \"$ZDOTDIR/.zshenv\"\n\
         __ca_user_zdotdir=\"$ZDOTDIR\"\n\
         ZDOTDIR=\"$__ca_integration_dir\"\n"
        .to_string();
    let files: [(&str, String); 4] = [
        (".zshenv", zshenv),
        (".zprofile", zsh_wrapper(".zprofile", "", false)),
        (".zshrc", zsh_wrapper(".zshrc", ZSH_HOOKS, false)),
        (".zlogin", zsh_wrapper(".zlogin", "", true)),
    ];
    for (name, content) in files {
        std::fs::write(dir.join(name), content)
            .with_context(|| format!("Failed to write the integration's {name}"))?;
    }
    Ok(())
}

fn bash_rcfile() -> String {
    format!(
        "# code-assistant shell integration: load what a login shell would\n\
         [ -f /etc/profile ] && builtin source /etc/profile\n\
         if [ -f ~/.bash_profile ]; then builtin source ~/.bash_profile\n\
         elif [ -f ~/.bash_login ]; then builtin source ~/.bash_login\n\
         elif [ -f ~/.profile ]; then builtin source ~/.profile\n\
         fi\n\
         {BASH_HOOKS}"
    )
}

/// The directory the shell starts in, when the session has none.
pub fn fallback_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shells_are_recognized_by_name() {
        assert_eq!(ShellKind::of("/bin/zsh"), ShellKind::Zsh);
        assert_eq!(ShellKind::of("/opt/homebrew/bin/bash"), ShellKind::Bash);
        assert_eq!(ShellKind::of("-zsh"), ShellKind::Zsh);
        assert_eq!(ShellKind::of("/usr/bin/fish"), ShellKind::Other);
    }

    #[test]
    fn zsh_wrappers_load_the_users_files_and_hand_zdotdir_back() {
        let dir = tempfile::tempdir().unwrap();
        write_zsh_scripts(dir.path()).unwrap();
        let zshenv = std::fs::read_to_string(dir.path().join(".zshenv")).unwrap();
        assert!(zshenv.contains("__ca_integration_dir=\"$ZDOTDIR\""));
        assert!(zshenv.contains("source \"$ZDOTDIR/.zshenv\""));
        let zshrc = std::fs::read_to_string(dir.path().join(".zshrc")).unwrap();
        assert!(zshrc.contains("source \"$ZDOTDIR/.zshrc\""));
        assert!(zshrc.contains("precmd_functions=(__ca_precmd"));
        let zlogin = std::fs::read_to_string(dir.path().join(".zlogin")).unwrap();
        assert!(zlogin.contains("unset ZDOTDIR"));
    }

    /// The hooks run first and last of the prompt commands, around the ones
    /// already set: as array elements where bash runs them all (5.1 and
    /// later), as lines of the one command older versions run.
    #[cfg(unix)]
    #[test]
    fn bash_hooks_surround_existing_prompt_commands() {
        let layout = |setup: &str| {
            let script = format!(
                "{setup}\n{BASH_HOOKS}\ntrap - DEBUG\n\
                 (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )) \
                 && echo arrays || echo scalar\n\
                 printf '[%s]' \"${{PROMPT_COMMAND[@]}}\""
            );
            let output = process_env::std_command("/bin/bash")
                .args(["--norc", "--noprofile", "-c", &script])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let output = String::from_utf8(output.stdout).unwrap();
            let (mode, layout) = output.split_once('\n').unwrap();
            (mode == "arrays", layout.to_string())
        };
        if !Path::new("/bin/bash").exists() {
            return;
        }

        let (_, none) = layout("unset PROMPT_COMMAND");
        assert_eq!(none, "[__ca_precmd\n__ca_at_prompt=1]");
        // A trailing `;` or blank must not break the command.
        let (_, scalar) = layout("PROMPT_COMMAND='history -a; '");
        assert_eq!(scalar, "[__ca_precmd\nhistory -a; \n__ca_at_prompt=1]");
        // How systemd's osc-context profile script adds its hook.
        let (arrays, array) =
            layout("PROMPT_COMMAND=('history -a' ''); PROMPT_COMMAND+=(__systemd_hook)");
        if arrays {
            assert_eq!(
                array,
                "[__ca_precmd][history -a][__systemd_hook][__ca_at_prompt=1]"
            );
        } else {
            assert_eq!(
                array,
                "[__ca_precmd\nhistory -a\n__ca_at_prompt=1][][__systemd_hook]"
            );
        }
    }

    /// Runs the real shells when they are installed: a command run at the
    /// interactive prompt is reported with its exit code.
    #[cfg(unix)]
    #[tokio::test]
    async fn real_shells_report_commands() {
        use super::super::integration::{CommandTracker, MarkerScanner};
        use std::sync::{Arc, Mutex};

        for shell in ["/bin/zsh", "/bin/bash"] {
            if !Path::new(shell).exists() {
                continue;
            }
            let home = tempfile::tempdir().unwrap();
            // A prompt hook appended the way systemd's osc-context profile
            // script does it; it must not count as the user's command.
            std::fs::write(
                home.path().join(".profile"),
                "__test_prompt_hook() { :; }\nPROMPT_COMMAND+=(__test_prompt_hook)\n",
            )
            .unwrap();
            let launch = launch(shell).unwrap();
            let mut config = pty_session::PtySpawnConfig::from_argv(launch.argv.clone());
            // A home of our own: no user configuration interferes.
            config.env = launch
                .env
                .iter()
                .filter(|(key, _)| key != "CODE_ASSISTANT_USER_ZDOTDIR")
                .cloned()
                .collect();
            config.env.push(("HOME".into(), path_string(home.path())));
            config.env.push((
                "CODE_ASSISTANT_USER_ZDOTDIR".into(),
                path_string(home.path()),
            ));
            config.working_dir = Some(home.path().to_path_buf());

            struct Collect(Arc<Mutex<Vec<u8>>>);
            impl pty_session::TerminalOutputSink for Collect {
                fn emit(&self, bytes: &[u8]) {
                    self.0.lock().unwrap().extend_from_slice(bytes);
                }
            }
            let collected = Arc::new(Mutex::new(Vec::new()));
            config.output_sink = Some(Arc::new(Collect(collected.clone())));
            let session = pty_session::PtySession::spawn(config).unwrap();

            // Wait for the first prompt, run a command, wait for the next.
            let mut found = Vec::new();
            let mut scanner = MarkerScanner::default();
            let mut tracker = CommandTracker::default();
            let mut sent = false;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while found.is_empty() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let bytes = std::mem::take(&mut *collected.lock().unwrap());
                for item in scanner.scan(&bytes) {
                    if let Some(command) = tracker.feed(item) {
                        found.push(command);
                    }
                }
                if !sent && tracker.at_prompt() {
                    session.write(b"echo hi there; false\r").unwrap();
                    sent = true;
                }
            }
            session.terminate();
            assert_eq!(found.len(), 1, "{shell}: no command reported");
            assert_eq!(found[0].command, "echo hi there; false", "{shell}");
            assert_eq!(found[0].exit_code, Some(1), "{shell}");
            assert_eq!(found[0].output, "hi there", "{shell}");
        }
    }
}
