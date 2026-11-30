//! The real [`Http`](crate::pairing::Http): ureq over rustls, to the
//! configured server only. Tests use a scripted fake instead.

use crate::pairing::Http;
use serde_json::Value;
use std::time::Duration;

pub struct UreqHttp {
    base: String,
    agent: ureq::Agent,
    user_agent: String,
}

impl UreqHttp {
    /// `server`: `https://tmuxedo.dev` (a trailing slash is fine). Plain
    /// `http://` is refused except for a loopback test server.
    pub fn new(server: &str) -> Result<Self, String> {
        let base = server.trim_end_matches('/').to_string();
        let loopback = base
            .strip_prefix("http://")
            .map(|rest| rest.split([':', '/']).next().unwrap_or(""))
            .is_some_and(|host| host == "127.0.0.1" || host == "localhost");
        if !base.starts_with("https://") && !loopback {
            return Err("the tmuxedo server must be an https:// address".into());
        }
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .redirects(0)
            .build();
        Ok(Self {
            base,
            agent,
            user_agent: format!("tmuxedo-windows/{}", crate::VERSION),
        })
    }

    fn send(&self, method: &str, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String> {
        let mut req = self
            .agent
            .request(method, &format!("{}/{}", self.base, path.trim_start_matches('/')))
            .set("User-Agent", &self.user_agent);
        if let Some(b) = bearer {
            req = req.set("Authorization", &format!("Bearer {b}"));
        }
        let resp = match req.send_json(body) {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(describe(&e)),
        };
        let status = resp.status();
        let json = resp.into_json::<Value>().unwrap_or(Value::Null);
        Ok((status, json))
    }
}

impl Http for UreqHttp {
    fn post(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String> {
        self.send("POST", path, body, bearer)
    }
    fn delete(&self, path: &str, body: &Value, bearer: Option<&str>) -> Result<(u16, Value), String> {
        self.send("DELETE", path, body, bearer)
    }
}

fn describe(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Transport(t) => match t.kind() {
            ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
                "tmuxedo could not be reached. Check this PC's internet connection.".into()
            }
            ureq::ErrorKind::Io => "tmuxedo could not be reached. Try again in a moment.".into(),
            _ => t.to_string(),
        },
        ureq::Error::Status(code, _) => format!("tmuxedo answered {code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_or_loopback() {
        assert!(UreqHttp::new("https://tmuxedo.dev/").is_ok());
        assert!(UreqHttp::new("http://127.0.0.1:3000").is_ok());
        assert!(UreqHttp::new("http://tmuxedo.dev").is_err());
        assert!(UreqHttp::new("http://localhost.example.com").is_err());
        assert!(UreqHttp::new("ftp://x").is_err());
        assert_eq!(
            UreqHttp::new("https://tmuxedo.dev/").unwrap().base,
            "https://tmuxedo.dev"
        );
    }
}
