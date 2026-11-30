//! `tmuxedo-helper` (windows.md §8.1).
//!
//! ```text
//! tmuxedo-helper service                 the service itself (the SCM starts it)
//! tmuxedo-helper install --owner <SID>   register the service (the installer, elevated)
//! tmuxedo-helper remove                  unregister it (the uninstaller, elevated)
//! tmuxedo-helper call <op> [json]        one request to the service (the owner)
//! tmuxedo-helper grant <folder>          give the account a folder (the owner)
//! tmuxedo-helper revoke <folder>         take it back (the owner)
//! tmuxedo-helper check-profile           is the owner's profile private (the owner)
//! ```

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(&args));
}

#[cfg(not(windows))]
fn run(_args: &[String]) -> i32 {
    eprintln!("tmuxedo-helper runs on Windows only");
    2
}

#[cfg(windows)]
fn run(args: &[String]) -> i32 {
    use tmuxedo_helper::proto::Request;
    use tmuxedo_helper::win;
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let account_sid = || -> Result<String, String> {
        win::account::sid()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "separate-user mode is not set up".to_string())
    };
    let r: Result<String, String> = match a.as_slice() {
        ["service"] => win::service::run().map(|_| String::new()).map_err(|e| e.to_string()),
        ["install", "--owner", sid] => win::install::install(sid).map(|_| "installed".into()),
        ["remove"] => win::install::remove().map(|_| "removed".into()),
        ["call", op, rest @ ..] => {
            let mut v = rest
                .first()
                .map(|j| serde_json::from_str(j).map_err(|e| e.to_string()))
                .transpose()
                .map(|o| o.unwrap_or_else(|| serde_json::json!({})));
            if let Ok(serde_json::Value::Object(m)) = &mut v {
                m.insert("op".into(), serde_json::Value::String(op.to_string()));
            }
            v.and_then(|v| {
                let line = v.to_string();
                tmuxedo_helper::proto::parse(line.as_bytes()).map_err(|(c, m)| format!("{c}: {m}"))
            })
            .and_then(|req: Request| win::client::call(&req))
            .map(|v| v.to_string())
        }
        ["grant", dir] => account_sid().and_then(|sid| win::grant::grant(std::path::Path::new(dir), &sid)),
        ["revoke", dir] => {
            account_sid().and_then(|sid| win::grant::revoke(std::path::Path::new(dir), &sid).map(|_| "revoked".into()))
        }
        ["check-profile"] => (|| {
            let profile = tmuxedo_holder::platform::windows_dirs().map_err(|e| e.to_string())?.profile;
            let aces = win::grant::aces(&profile).map_err(|e| e.to_string())?;
            let also = account_sid().ok();
            let who = tmuxedo_helper::acl::exposed(&aces, &also.iter().map(String::as_str).collect::<Vec<_>>());
            if who.is_empty() {
                Ok(format!("{profile}: private"))
            } else {
                Err(format!("{profile} can be read by {}", who.join(", ")))
            }
        })(),
        _ => Err("usage: tmuxedo-helper service | install --owner <SID> | remove | call <op> [json] | grant <folder> | revoke <folder> | check-profile".into()),
    };
    match r {
        Ok(out) => {
            if !out.is_empty() {
                println!("{out}");
            }
            0
        }
        Err(e) => {
            eprintln!("tmuxedo-helper: {e}");
            1
        }
    }
}
