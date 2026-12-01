use ddg_agents_os::shell::{cached_login_path, find_executable_in_path};
use std::{env, process::Command};

pub(crate) fn docker_command() -> Command {
    if let Some(bin) = find_executable_in_path("docker", env::var_os("PATH").as_deref()) {
        return Command::new(bin);
    }
    if let Some(path) = cached_login_path()
        && let Some(bin) = find_executable_in_path("docker", Some(path))
    {
        let mut cmd = Command::new(bin);
        // Docker credential helpers and CLI plugins also need the login PATH.
        cmd.env("PATH", path);
        return cmd;
    }
    Command::new("docker")
}

pub(crate) fn tokio_docker_command() -> tokio::process::Command {
    tokio::process::Command::from(docker_command())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::Path,
    };

    fn script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn docker_path_precedence_and_fallback() {
        const CASE: &str = "DDG_TEST_DOCKER_PATH_CASE";
        if let Ok(case) = env::var(CASE) {
            let home = std::path::PathBuf::from(env::var_os("HOME").unwrap());
            let inherited = home.join("inherited");
            let login = home.join("login tools");
            let marker = home.join("probe");
            let cmd = docker_command();
            if case == "inherited" {
                assert_eq!(cmd.get_program(), inherited.join("docker").as_os_str());
                assert!(cmd.get_envs().next().is_none());
                assert!(!marker.exists(), "inherited Docker must skip the probe");
            } else {
                assert_eq!(cmd.get_program(), login.join("docker").as_os_str());
                assert_eq!(fs::read(&marker).unwrap(), b"p");
                assert_eq!(crate::discover_docker_containers(), ["fixture-container"]);
                assert_eq!(fs::read(&marker).unwrap(), b"p", "probe should be cached");
            }
            assert_eq!(env::var_os("PATH").as_deref(), Some(inherited.as_os_str()));
            return;
        }

        // Use a fresh process for each case to isolate the environment and OnceLock.
        let root = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(ddg_agents_proto::id::generate_message_id().unwrap());
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        for name in ["present", "missing"] {
            let home = root.join(name);
            let inherited = home.join("inherited");
            let login = home.join("login tools");
            fs::create_dir_all(&inherited).unwrap();
            fs::create_dir(&login).unwrap();
            script(
                &home.join("sh"),
                r#"#!/bin/sh
printf p >> "$HOME/probe"
printf '%s%s%s' "$DDG_PATH_START" "$HOME/login tools" "$DDG_PATH_END"
"#,
            );
            script(
                &login.join("docker"),
                "#!/bin/sh\ndocker-credential-fixture\n",
            );
            script(
                &login.join("docker-credential-fixture"),
                "#!/bin/sh\nprintf 'fixture-container\\n'\n",
            );
            if name == "present" {
                script(&inherited.join("docker"), "#!/bin/sh\nexit 0\n");
            }
        }
        let results = [("present", "inherited"), ("missing", "login")].map(|(name, case)| {
            let home = root.join(name);
            Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "docker_bin::tests::docker_path_precedence_and_fallback",
                    "--nocapture",
                ])
                .env_clear()
                .env(CASE, case)
                .env("HOME", &home)
                .env("ZDOTDIR", &home)
                .env("SHELL", home.join("sh"))
                .env("PATH", home.join("inherited"))
                .env("DDG_DISABLE_LOGIN_PATH_IMPORT", "0")
                .output()
        });
        fs::remove_dir_all(root).unwrap();
        for result in results {
            let output = result.unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
