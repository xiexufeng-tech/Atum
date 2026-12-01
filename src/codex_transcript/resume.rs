//! Extract only an explicit local TUI resume UUID. Unknown flags and other
//! subcommands have no binding authority.
pub(super) fn thread_id<'a>(args: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut args = args.into_iter().peekable();
    let mut resume = false;
    let mut options = true;
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            if !resume {
                return None;
            }
            options = false;
            continue;
        }
        if options && arg.starts_with('-') {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(f, v)| (f, Some(v)));
            match flag {
                "--no-alt-screen"
                | "--no-daemon"
                | "--strict-config"
                | "--oss"
                | "--search"
                | "--worktree"
                | "--approve-for-me"
                | "--dangerously-bypass-hook-trust"
                | "--dangerously-bypass-approvals-and-sandbox"
                    if inline.is_none() => {}
                "--all" | "--include-non-interactive" if resume && inline.is_none() => {}
                "--config"
                | "--model"
                | "--profile"
                | "--sandbox"
                | "--cd"
                | "--ask-for-approval"
                | "--enable"
                | "--disable"
                | "--local-provider"
                | "--add-dir"
                | "--remote-auth-token-env" => {
                    if inline.is_none() {
                        args.next()?;
                    }
                }
                _ if flag == "--image" || arg.starts_with("-i") => {
                    if matches!(arg, "--image" | "-i") {
                        args.next()?;
                    }
                    // A trailing token can still be an image. Wait for an
                    // option boundary before recognizing further positionals.
                    while args.next_if(|next| !next.starts_with('-')).is_some() {}
                }
                // The CLI assigns values attached to these short options to
                // that option (-mMODEL, -ckey=value), never to the subcommand.
                _ if !arg.starts_with("--")
                    && arg.as_bytes().get(1).is_some_and(|c| b"cmpsCa".contains(c)) =>
                {
                    if arg.len() == 2 {
                        args.next()?;
                    }
                }
                // A remote endpoint or --last cannot identify a local UUID.
                _ => return None,
            }
        } else if !resume {
            if arg != "resume" {
                return None;
            }
            resume = true;
        } else {
            positional.push(arg);
            if positional.len() > 2 {
                return None;
            }
        }
    }
    positional
        .first()
        .copied()
        .filter(|id| super::rollout::valid_uuid(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_options_before_and_after_resume_and_only_an_explicit_local_uuid() {
        const ID: &str = "019abc00-afed-7100-0000-000000000001";
        for args in [
            vec!["--no-alt-screen", "resume", ID],
            vec![
                "-m",
                "model",
                "-cmodel=\"test\"",
                "--cd=/tmp",
                "resume",
                "--all",
                ID,
                "a prompt",
            ],
            vec![
                "--enable",
                "daemon_auto_start",
                "resume",
                "--include-non-interactive",
                "--",
                ID,
                "--last",
            ],
            vec!["resume", ID, "--no-alt-screen"],
            vec!["--image=one.png", "--no-alt-screen", "resume", ID],
        ] {
            assert_eq!(thread_id(args), Some(ID));
        }
        for args in [
            vec!["exec", "resume", ID],
            vec!["-c", "resume", ID],
            vec!["-c", "name=\"resume\"", ID],
            vec!["--model=resume", ID],
            vec!["--unknown", "resume", ID],
            vec!["--", "resume", ID],
            vec!["--remote", "ws://other", "resume", ID],
            vec!["resume", "--last", ID],
            vec!["resume", "thread name", ID],
            vec!["--image", "one", "resume", ID],
        ] {
            assert_eq!(thread_id(args), None);
        }
    }
}
