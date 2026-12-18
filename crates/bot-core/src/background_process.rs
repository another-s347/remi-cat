//! Captured background processes must not create a Windows console window.
//! Do not use this for interactive PTYs or detached service processes.

use std::ffi::OsStr;

pub fn suppress_console(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW; pipes still work.
    }
    #[cfg(not(windows))]
    let _ = command;
}

pub fn std_command(program: impl AsRef<OsStr>) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    suppress_console(&mut command);
    command
}

pub fn tokio_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    tokio::process::Command::from(std_command(program))
}

#[cfg(all(test, windows))]
pub(crate) mod tests {
    use super::*;

    pub(crate) const CONSOLE_PROBE: &str = r#"Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class Probe { [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow(); }'; [Console]::Write([Probe]::GetConsoleWindow().ToInt64()); [Console]::Error.Write('stderr-ok'); exit 7"#;

    pub(crate) fn verify(output: std::process::Output) {
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "0");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "stderr-ok");
    }

    #[test]
    fn captured_std_child_has_no_console_and_preserves_output() {
        verify(
            std_command("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", CONSOLE_PROBE])
                .output()
                .expect("PowerShell probe"),
        );
    }

    #[tokio::test]
    async fn captured_tokio_child_has_no_console_and_preserves_output() {
        verify(
            tokio_command("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", CONSOLE_PROBE])
                .output()
                .await
                .expect("PowerShell probe"),
        );
    }
}
