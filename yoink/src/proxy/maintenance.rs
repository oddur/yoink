//! Maintenance mode: the proxy answers the requests of a routed service
//! with a 503 page instead of the upstream.
//!
//! ## Where the state lives
//!
//! Each `yoink up` renders the full Caddy config and replaces the old
//! one with `/load`. Thus the state cannot live only in the pushed
//! config: the next push would remove it. The state is a small JSON
//! file, [`STATE_FILE`], in the directory [`STATE_DIR`] of the proxy
//! container. That directory is the `yoink_caddy_config` volume, next to
//! Caddy's `autosave.json`. Every Caddy push of yoink reads the file
//! first and renders the routes of the services in it as a static 503
//! response, see [`crate::proxy::admin::push_rendered`].
//!
//! - A restart of the proxy, a recreate by a deploy, and a host reboot
//!   keep the volume, so they keep the state. Caddy resumes
//!   `autosave.json`, which holds the last push, with the 503 routes.
//! - The state is on the host whose proxy it changes. Two operators,
//!   or CI, see the same state. A file on the operator machine would
//!   not do that.
//! - yoink reads and writes the file through the Docker archive API.
//!   The proxy image needs no shell, and no SSH session other than the
//!   Docker connection is necessary.
//! - A container label cannot change without a recreate of the proxy,
//!   which drops ports 80 and 443 for a moment.
//!
//! `yoink down` without `--service` removes the volume only with
//! `--volumes`. Then the state goes with it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::base::host::Host;
use crate::config::{PROXY_SERVICE_NAME, ServiceConfig};
use crate::docker_ops::{DockerError, DockerOps};

/// The directory of the state file in the proxy container: the mount
/// point of the `yoink_caddy_config` volume.
pub const STATE_DIR: &str = "/config";
/// The name of the state file in [`STATE_DIR`].
pub const STATE_FILE: &str = "yoink-maintenance.json";
/// The `Retry-After` header of the 503 response, in seconds.
pub const RETRY_AFTER_SECS: u32 = 300;
/// The format version of the state file that this yoink writes.
const STATE_VERSION: u32 = 1;

/// The services in maintenance on one proxy host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceState {
    #[serde(default = "state_version")]
    version: u32,
    #[serde(default)]
    services: BTreeMap<String, Entry>,
}

fn state_version() -> u32 {
    STATE_VERSION
}

/// One service in maintenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// RFC 3339 UTC time of the `yoink maintenance on`.
    since: String,
    /// `$USER@$HOSTNAME` of the operator.
    by: String,
    /// `--message`, as the operator typed it. The page escapes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl Entry {
    #[must_use]
    pub fn since(&self) -> &str {
        &self.since
    }
    #[must_use]
    pub fn by(&self) -> &str {
        &self.by
    }
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

impl MaintenanceState {
    /// The entry of `service`, when it is in maintenance.
    #[must_use]
    pub fn entry(&self, service: &str) -> Option<&Entry> {
        self.services.get(service)
    }

    /// The names of the services in maintenance, sorted.
    pub fn services(&self) -> impl Iterator<Item = &str> {
        self.services.keys().map(String::as_str)
    }

    /// Put `service` in maintenance. When it is in maintenance, keep its
    /// time and operator, and replace its message only with `Some`.
    pub fn turn_on(&mut self, service: &str, message: Option<&str>, by: &str) {
        self.version = STATE_VERSION;
        if let Some(entry) = self.services.get_mut(service) {
            if let Some(message) = message {
                entry.message = Some(message.to_string());
            }
            return;
        }
        self.services.insert(
            service.to_string(),
            Entry {
                since: humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string(),
                by: by.to_string(),
                message: message.map(str::to_string),
            },
        );
    }

    /// Take `service` out of maintenance. False when it was not in it.
    pub fn turn_off(&mut self, service: &str) -> bool {
        self.services.remove(service).is_some()
    }

    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let state: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if state.version > STATE_VERSION {
            return Err(format!(
                "format version {} is newer than this yoink knows ({STATE_VERSION}). Update yoink",
                state.version
            ));
        }
        Ok(state)
    }
}

#[derive(Debug, Error)]
pub enum StateError {
    #[error(transparent)]
    Docker(#[from] DockerError),
    /// The file is there, but yoink cannot parse it. Each Caddy push of
    /// the host stops until `yoink maintenance off --reset` replaces it.
    #[error(
        "{STATE_DIR}/{STATE_FILE} in {container} on {host} is not valid: {error}. To replace \
         it with the empty state (maintenance off for every service on the host), run \
         `yoink maintenance off --reset --host {host}`"
    )]
    Invalid {
        host: String,
        container: String,
        error: String,
    },
}

/// The name of the running proxy container on `host`. `None` when no
/// proxy runs.
pub async fn running_proxy(
    ops: &dyn DockerOps,
    host: &Host,
) -> Result<Option<String>, DockerError> {
    let label = format!("yoink.service={PROXY_SERVICE_NAME}");
    let containers = ops.list_containers_by_label(host, &label).await?;
    Ok(containers
        .into_iter()
        .find(crate::docker_ops::ContainerInfo::is_running)
        .map(|c| c.name))
}

/// Read the state from the proxy container `proxy`. A missing file is
/// the empty state: no service is in maintenance.
pub async fn read(
    ops: &dyn DockerOps,
    host: &Host,
    proxy: &str,
) -> Result<MaintenanceState, StateError> {
    let path = format!("{STATE_DIR}/{STATE_FILE}");
    let Some(bytes) = ops.read_container_file(host, proxy, &path).await? else {
        return Ok(MaintenanceState::default());
    };
    MaintenanceState::parse(&bytes).map_err(|error| StateError::Invalid {
        host: host.address.clone(),
        container: proxy.to_string(),
        error,
    })
}

/// Write `state` to the proxy container `proxy`.
pub async fn write(
    ops: &dyn DockerOps,
    host: &Host,
    proxy: &str,
    state: &MaintenanceState,
) -> Result<(), StateError> {
    let mut bytes = serde_json::to_vec_pretty(state).expect("the state always serializes");
    bytes.push(b'\n');
    ops.write_container_file(host, proxy, STATE_DIR, STATE_FILE, &bytes)
        .await?;
    Ok(())
}

/// The Caddy handler that answers each request of `svc` with status
/// 503 and the maintenance page. The `Retry-After` header tells clients
/// and crawlers when to try again.
pub(crate) fn response_handler(svc: &ServiceConfig, entry: &Entry) -> Value {
    json!({
        "handler": "static_response",
        "status_code": 503,
        "headers": {
            "Content-Type": ["text/html; charset=utf-8"],
            "Retry-After": [RETRY_AFTER_SECS.to_string()],
            "Cache-Control": ["no-store"],
        },
        "body": page(svc, entry),
    })
}

/// The `maintenance_page:` file of `svc`, else the built-in page with
/// the escaped `--message`. The built-in page has no `{`: Caddy reads
/// `{…}` in the body as a placeholder.
fn page(svc: &ServiceConfig, entry: &Entry) -> String {
    if let Some(html) = &svc.maintenance_page_html {
        return html.clone();
    }
    let text = entry.message().map_or_else(
        || "The site is down for maintenance. Try again later.".to_string(),
        escape_html,
    );
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex\">\n<title>Down for maintenance</title>\n\
         </head>\n<body style=\"font-family: sans-serif; max-width: 36em; margin: 4em auto; \
         padding: 0 1em; line-height: 1.5\">\n<h1>Down for maintenance</h1>\n<p>{text}</p>\n\
         </body>\n</html>\n"
    )
}

/// Escape `text` for an HTML text node. `{` and `}` become character
/// references too, so that Caddy does not read them as a placeholder.
#[must_use]
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '{' => out.push_str("&#123;"),
            '}' => out.push_str("&#125;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests;
