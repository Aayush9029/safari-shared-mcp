use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::Duration,
};

use crate::{LABEL, home};

fn launchctl(arguments: &[&str]) -> Result<Output, String> {
    Command::new("/bin/launchctl")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("Could not run launchctl: {error}"))
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn is_loaded() -> Result<bool, String> {
    launchctl(&["print", &format!("{}/{LABEL}", domain())]).map(|output| output.status.success())
}

/// The path that survives an upgrade: Homebrew replaces `Cellar/<name>/<version>` and keeps `opt/<name>`.
fn stable_program(executable: &Path) -> PathBuf {
    let parts: Vec<_> = executable.components().collect();
    let cellar = parts
        .iter()
        .position(|part| part.as_os_str() == "Cellar")
        .filter(|index| parts.len() > index + 3);
    if let Some(index) = cellar {
        let mut stable: PathBuf = parts[..index].iter().collect();
        stable.push("opt");
        stable.push(parts[index + 1]);
        stable.extend(&parts[index + 3..]);
        if fs::canonicalize(&stable).is_ok_and(|target| target == executable) {
            return stable;
        }
    }
    executable.into()
}

fn plist(program: &Path, log: &Path) -> String {
    let escape = |path: &Path| {
        path.to_string_lossy()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let (program, log) = (escape(program), escape(log));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>serve</string>
	</array>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>ExitTimeOut</key>
	<integer>40</integer>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

fn unload() -> Result<(), String> {
    launchctl(&["bootout", &format!("{}/{LABEL}", domain())])?;
    for _ in 0..450 {
        if !is_loaded()? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err("launchd did not unload the old service.".into())
}

/// Installs the per-user job. An existing definition or a running session is replaced only with `replace`.
pub fn install(replace: bool) -> Result<String, String> {
    let home = home()?;
    let agents = home.join("Library/LaunchAgents");
    let path = agents.join(format!("{LABEL}.plist"));
    let program = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| format!("Could not find this program: {error}"))?;
    let logs = home.join("Library/Logs");
    let wanted = plist(&stable_program(&program), &logs.join("safari-shared.log"));
    let loaded = is_loaded()?;
    let current = fs::read(&path).ok();
    let same = current.as_deref() == Some(wanted.as_bytes());
    if same && loaded && !replace {
        return Ok("The service is already installed.".into());
    }
    if !replace && !same && fs::symlink_metadata(&path).is_ok() {
        return Err(format!(
            "{} already exists with different contents. Run `safari-shared-mcp install --replace` to replace it.",
            path.display()
        ));
    }
    if !replace && loaded {
        return Err("A service with this name is already loaded. `safari-shared-mcp install --replace` replaces it, which ends the shared session and its sign-ins.".into());
    }
    let staged = agents.join(format!(".{LABEL}.{}", std::process::id()));
    fs::create_dir_all(&agents)
        .and_then(|()| fs::create_dir_all(&logs))
        .and_then(|()| fs::write(&staged, &wanted))
        .map_err(|error| format!("Could not write the service definition: {error}"))?;
    if loaded && let Err(error) = unload() {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    fs::rename(&staged, &path)
        .map_err(|error| format!("Could not write {}: {error}", path.display()))?;
    let started = launchctl(&["bootstrap", &domain(), &path.to_string_lossy()])?;
    if !started.status.success() {
        return Err(format!(
            "launchd refused the service: {}",
            String::from_utf8_lossy(&started.stderr).trim()
        ));
    }
    Ok("Installed. The service starts with the first client.".into())
}

/// Stops the service and removes its definition.
pub fn uninstall() -> Result<String, String> {
    let path = home()?.join(format!("Library/LaunchAgents/{LABEL}.plist"));
    // Without a definition in this home folder, a loaded job belongs to another installation.
    if fs::symlink_metadata(&path).is_err() {
        return Ok("The service is not installed.".into());
    }
    if is_loaded()? {
        unload()?;
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok("Removed.".into()),
        Err(error) => Err(format!("Could not remove {}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homebrew_program_path_survives_an_upgrade() {
        let root = std::env::temp_dir().join(format!("ssm-brew-{}", std::process::id()));
        let keg = root.join("Cellar/tool/1.0/bin");
        fs::create_dir_all(&keg).unwrap();
        fs::create_dir_all(root.join("opt")).unwrap();
        fs::write(keg.join("tool"), "").unwrap();
        let _ = std::os::unix::fs::symlink("../Cellar/tool/1.0", root.join("opt/tool"));
        let root = fs::canonicalize(&root).unwrap();
        assert_eq!(
            stable_program(&root.join("Cellar/tool/1.0/bin/tool")),
            root.join("opt/tool/bin/tool")
        );
        let foreign = root.join("Cellar/other/1.0/bin/tool");
        assert_eq!(stable_program(&foreign), foreign);
        fs::remove_dir_all(root).unwrap();
    }
}
