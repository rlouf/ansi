//! Generate shell completions directly from the frontend command grammar.
use super::{
    CliError,
    args::{Cli, SharedArgs},
    io_error, reject_shared_options,
};
use crate::ui::terminal::{stderr_is_terminal, zsh};
use clap::CommandFactory;
use clap_complete::Shell;
use std::io::{self, Write as _};

pub(super) fn run(shell: Shell, shared: SharedArgs) -> Result<u8, CliError> {
    reject_shared_options(&shared, "completions")?;
    let completion = completion_script(shell);
    if let Err(error) = io::stdout().write_all(&completion)
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(io_error(error));
    }
    render_completion_guidance(shell);
    Ok(0)
}

fn completion_script(shell: Shell) -> Vec<u8> {
    let mut command = Cli::command();
    let mut completion = Vec::new();
    clap_complete::generate(shell, &mut command, "ansi", &mut completion);
    if shell != Shell::Zsh {
        return completion;
    }
    let completion = String::from_utf8(completion).expect("clap emits UTF-8 completion scripts");
    zsh::completion_script(&completion).into_bytes()
}

fn render_completion_guidance(shell: Shell) {
    if !stderr_is_terminal() {
        return;
    }
    let guidance = match shell {
        Shell::Bash => {
            "Install with: ansi completions bash > ~/.local/share/bash-completion/completions/ansi"
        }
        Shell::Zsh => "Install with: ansi completions zsh > ~/.zfunc/_ansi",
        Shell::Fish => "Install with: ansi completions fish > ~/.config/fish/completions/ansi.fish",
        Shell::PowerShell => "Install with: ansi completions powershell > ansi.ps1",
        Shell::Elvish => "Install with: ansi completions elvish > ~/.config/elvish/lib/ansi.elv",
        _other => "Install the generated script where your shell loads completions",
    };
    eprintln!("{guidance}");
}
