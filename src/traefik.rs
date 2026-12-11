//! Traefik, told the routing table it serves through the dynamic configuration its file
//! provider watches, which it takes up without a restart, and the ports it answers a route
//! on by no name through its starting configuration, which it takes up when it starts.

pub mod config;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use lemonfiber_adapter_kit::endpoint::Endpoint;
use lemonfiber_adapter_kit::shared::{Shared, SharedName, Unshared};
use lemonfiber_ports::http::{Method, Request};
use lemonfiber_ports::service::{Applied, Failure, Proxying, Routing, Tls};
use serde_json::Value;

use self::config::{Refused, DYNAMIC, STARTING, TABLE};

/// What a failure names Traefik as.
pub const SERVICE: &str = "Traefik";

/// Where Traefik says it serves, which its health check asks.
pub const HEALTH: &str = "/ping";

const MODE: u32 = 0o644;

/// One Traefik, told what to serve through its configuration directory.
pub struct Traefik {
    directory: PathBuf,
    serving: Endpoint,
}

impl Traefik {
    /// The Traefik whose configuration directory is shared at `directory`, serving HTTP at
    /// `serving`.
    #[must_use]
    pub fn at(directory: &Path, serving: Endpoint) -> Self {
        Self {
            directory: directory.to_path_buf(),
            serving,
        }
    }

    /// Whether Traefik's configuration directory is there to write and Traefik answers its ping
    /// with a success.
    pub async fn answers(&self) -> bool {
        let held = tokio::fs::metadata(&self.directory)
            .await
            .is_ok_and(|held| held.is_dir());
        held && self
            .serving
            .send(&asked(&self.serving))
            .await
            .is_ok_and(|answer| answer.is_success())
    }

    async fn read(&self, file: &str) -> Result<Option<Vec<u8>>, Failure> {
        Shared::at(&self.directory)
            .read(&SharedName::new(file).map_err(unshared)?)
            .await
            .map_err(unshared)
    }

    async fn put(&self, file: &str, contents: Vec<u8>) -> Result<(), Failure> {
        Shared::at(&self.directory)
            .write(&SharedName::new(file).map_err(unshared)?, contents, MODE)
            .await
            .map_err(unshared)
    }

    async fn written(&self) -> Result<Option<Routing>, Failure> {
        self.read(TABLE)
            .await?
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|_| refused("the table written could not be read"))
            })
            .transpose()
    }

    async fn configuration(&self) -> Result<Value, Failure> {
        let bytes = self
            .read(DYNAMIC)
            .await?
            .ok_or_else(|| refused("its configuration is not there"))?;
        String::from_utf8(bytes)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .ok_or_else(|| refused("its configuration could not be read"))
    }

    /// The starting configuration answering `table`'s ports, where it is not the one
    /// written: nothing where there is none and the table answers no route on a port.
    async fn starting(&self, table: &Routing) -> Result<Option<Value>, Failure> {
        let Some(bytes) = self.read(STARTING).await? else {
            return if table.routes.iter().any(|route| route.lan.is_some()) {
                Err(refused("its starting configuration is not there"))
            } else {
                Ok(None)
            };
        };
        let starting: Value = String::from_utf8(bytes)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .ok_or_else(|| refused("its starting configuration could not be read"))?;
        let started = config::started(&starting, table).map_err(|why| refused(&said(&why)))?;
        Ok((started != starting).then_some(started))
    }

    /// Write `started` as the starting configuration where there is one to write, saying
    /// whether Traefik takes the table up at once or once it starts again.
    async fn start(&self, started: Option<Value>) -> Result<Applied, Failure> {
        let Some(started) = started else {
            return Ok(Applied::Now);
        };
        self.put(STARTING, serialized(&started)).await?;
        Ok(Applied::OnRestart)
    }
}

/// A plain `GET` of its ping, which Traefik answers once it serves.
fn asked(serving: &Endpoint) -> Request {
    Request {
        method: Method::Get,
        url: serving.url(HEALTH),
        headers: Vec::new(),
        body: None,
        pinned: None,
        deadline: None,
    }
}

#[async_trait]
impl Proxying for Traefik {
    async fn apply(&self, table: &Routing) -> Result<Applied, Failure> {
        let configuration = rendered(table)?;
        let started = self.starting(table).await?;
        self.put(TABLE, serde_json::to_vec(table).unwrap_or_default())
            .await?;
        self.put(DYNAMIC, serialized(&configuration)).await?;
        let applied = self.start(started).await?;
        if &self.routing().await? == table {
            Ok(applied)
        } else {
            Err(refused("the table written reads back as another"))
        }
    }

    async fn routing(&self) -> Result<Routing, Failure> {
        let Some(table) = self.written().await? else {
            return Ok(Routing {
                tls: Tls::Automatic,
                routes: Vec::new(),
            });
        };
        let rendered = rendered(&table)?;
        if self.starting(&table).await?.is_some() {
            return Err(refused(
                "its starting configuration does not answer the table's ports",
            ));
        }
        if self.configuration().await? == rendered {
            Ok(table)
        } else {
            Err(refused(
                "its configuration is not the one written from the table",
            ))
        }
    }

    async fn reload(&self) -> Result<Applied, Failure> {
        let mut applied = Applied::Now;
        if let Some(table) = self.written().await? {
            let configuration = rendered(&table)?;
            let started = self.starting(&table).await?;
            self.put(DYNAMIC, serialized(&configuration)).await?;
            applied = self.start(started).await?;
        }
        self.routing().await.map(|_| applied)
    }
}

fn rendered(table: &Routing) -> Result<Value, Failure> {
    config::rendered(table).map_err(|why| refused(&said(&why)))
}

fn serialized(configuration: &Value) -> Vec<u8> {
    toml::to_string(configuration)
        .unwrap_or_default()
        .into_bytes()
}

fn said(why: &Refused) -> String {
    match why {
        Refused::Outside(file) => {
            format!("{file:?} is not a plain file beneath the proxy's configuration directory")
        }
        Refused::Unnamed(name) => format!("{name:?} is not a plain DNS name"),
        Refused::Twice(name) => format!("{name:?} is the name of two routes"),
        Refused::Unhosted(host) => format!("{host:?} is not a DNS name or an IPv4 address"),
        Refused::Unported(port) => format!("{port} is not a port a service answers on"),
        Refused::Shared(port) => {
            format!("{port} is a port two routes, or a route and Traefik's own, answer on")
        }
    }
}

fn refused(detail: &str) -> Failure {
    Failure::Refused {
        service: SERVICE.to_owned(),
        detail: detail.to_owned(),
    }
}

fn unshared(why: Unshared) -> Failure {
    match why {
        Unshared::Failed(..) => Failure::Unavailable {
            service: SERVICE.to_owned(),
        },
        refusal => refused(&refusal.to_string()),
    }
}

#[cfg(test)]
pub(crate) mod tests;
