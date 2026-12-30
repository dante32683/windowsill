//! The command line (plan.md stage 3, "Installing, starting, updating, removing"). Pure, so it is tested
//! without a service or elevation.
use crate::host::Hooks;
use scout_index_protocol::PIPE_NAME;
use std::time::Duration;

pub const USAGE: &str = "\
usage: scout-index <command>

  status [--pipe NAME]        print the running service's status (any user)
  install [--allow-dev-path]  install or update the ScoutIndex service and start it (elevated)
  uninstall [--purge]         stop and remove the service; --purge also deletes %ProgramData%\\Scout (elevated)
  console [--pipe NAME] [--rebuild-after SECONDS]
                              run the index in this terminal until Ctrl+C (elevated); --rebuild-after
                              forces a rebuild that long after start (builds with the inject feature only)
  service                     what the service manager runs; not for people
";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Service,
    Console { pipe: String, hooks: Hooks },
    Install { allow_dev_path: bool },
    Uninstall { purge: bool },
    Status { pipe: String },
}

/// Parse the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some((command, rest)) = args.split_first() else {
        return Err("no command".into());
    };
    let pipe = |rest: &[String]| -> Result<String, String> {
        match rest {
            [] => Ok(PIPE_NAME.to_owned()),
            [flag, name] if flag == "--pipe" => pipe_name(name),
            _ => Err(format!("unexpected arguments: {}", rest.join(" "))),
        }
    };
    let flag = |rest: &[String], name: &str| -> Result<bool, String> {
        match rest {
            [] => Ok(false),
            [only] if only == name => Ok(true),
            _ => Err(format!("unexpected arguments: {}", rest.join(" "))),
        }
    };
    match command.as_str() {
        "service" if rest.is_empty() => Ok(Command::Service),
        "console" => console(rest),
        "status" => Ok(Command::Status { pipe: pipe(rest)? }),
        "install" => Ok(Command::Install {
            allow_dev_path: flag(rest, "--allow-dev-path")?,
        }),
        "uninstall" => Ok(Command::Uninstall {
            purge: flag(rest, "--purge")?,
        }),
        other => Err(format!("unknown command {other}")),
    }
}

fn pipe_name(name: &str) -> Result<String, String> {
    if !name.starts_with(r"\\.\pipe\") || name.len() <= r"\\.\pipe\".len() {
        return Err(format!(
            r"--pipe takes a local pipe name (\\.\pipe\...), not {name}"
        ));
    }
    Ok(name.to_owned())
}

/// `console`'s flags, each optional and in any order.
fn console(rest: &[String]) -> Result<Command, String> {
    let mut pipe = PIPE_NAME.to_owned();
    let mut hooks = Hooks::default();
    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        let Some(value) = flags.next() else {
            return Err(format!("{flag} needs a value"));
        };
        match flag.as_str() {
            "--pipe" => pipe = pipe_name(value)?,
            "--rebuild-after" if cfg!(feature = "inject") => {
                let seconds: u64 = value
                    .parse()
                    .map_err(|_| format!("--rebuild-after takes whole seconds, not {value}"))?;
                hooks.rebuild_after = Some(Duration::from_secs(seconds));
            }
            "--rebuild-after" => {
                return Err("--rebuild-after needs a build with the inject feature".into());
            }
            _ => return Err(format!("unexpected argument {flag}")),
        }
    }
    Ok(Command::Console { pipe, hooks })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Command, String> {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        parse(&args)
    }

    #[test]
    fn commands_and_their_flags() {
        assert_eq!(parsed("service"), Ok(Command::Service));
        assert_eq!(
            parsed("status"),
            Ok(Command::Status {
                pipe: PIPE_NAME.into()
            })
        );
        assert_eq!(
            parsed(r"console --pipe \\.\pipe\ScoutIndexTest"),
            Ok(Command::Console {
                pipe: r"\\.\pipe\ScoutIndexTest".into(),
                hooks: Hooks::default(),
            })
        );
        let forced = parsed(r"console --rebuild-after 30 --pipe \\.\pipe\T");
        if cfg!(feature = "inject") {
            assert_eq!(
                forced,
                Ok(Command::Console {
                    pipe: r"\\.\pipe\T".into(),
                    hooks: Hooks {
                        rebuild_after: Some(Duration::from_secs(30))
                    },
                })
            );
        } else {
            assert!(forced.is_err());
        }
        assert_eq!(
            parsed("install"),
            Ok(Command::Install {
                allow_dev_path: false
            })
        );
        assert_eq!(
            parsed("install --allow-dev-path"),
            Ok(Command::Install {
                allow_dev_path: true
            })
        );
        assert_eq!(
            parsed("uninstall --purge"),
            Ok(Command::Uninstall { purge: true })
        );
    }

    #[test]
    fn mistakes_are_refused() {
        assert!(parsed("").is_err());
        assert!(parsed("start").is_err());
        assert!(parsed("service now").is_err());
        assert!(parsed("install --purge").is_err());
        assert!(parsed("uninstall --allow-dev-path").is_err());
        assert!(parsed("console --pipe").is_err());
        assert!(parsed(r"console --pipe ScoutIndex").is_err());
        assert!(parsed(r"console --pipe \\.\pipe\").is_err());
        assert!(parsed(r"status --pipe \\server\pipe\ScoutIndex").is_err());
        assert!(parsed("console --rebuild-after").is_err());
        assert!(parsed("console --rebuild-after soon").is_err());
        assert!(parsed("console --verbose 1").is_err());
    }
}
