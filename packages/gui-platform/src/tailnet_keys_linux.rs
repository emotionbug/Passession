//! Secret Service over the user's session bus. `plain` sends the key unencrypted
//! over D-Bus; persistence and access control belong to the keyring provider.

use super::{SERVICE, backend::Credential};
use futures_util::StreamExt as _;
use keyring_core::{Error, Result};
use std::collections::HashMap;
use zbus::{Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Proxy, Variant, block_on};

const BUS: &str = "org.freedesktop.secrets";
const DEFAULT: &str = "default";

// The blocking worker holds STORE_LOCK across the entire operation. Each operation
// owns its connection, so disconnecting also closes its Secret Service session.
pub(super) struct Session<'a> {
    service: Proxy<'static>,
    path: OwnedObjectPath,
    identity: &'a str,
}

impl<'a> Session<'a> {
    pub(super) fn open(identity: &'a str) -> Result<Self> {
        block_on(async {
            let connection = Connection::session().await?;
            let service = Proxy::new(
                &connection,
                BUS,
                "/org/freedesktop/secrets",
                "org.freedesktop.Secret.Service",
            )
            .await?;
            let (_, path): (OwnedVariant, OwnedObjectPath) = service
                .call("OpenSession", &("plain", Variant::from("")))
                .await?;
            if path.as_str() == "/" {
                return Err(zbus::Error::InvalidReply);
            }
            Ok(Self {
                service,
                path,
                identity,
            })
        })
        .map_err(storage_error)
    }

    fn attributes(&self) -> HashMap<&str, &str> {
        HashMap::from([
            ("service", SERVICE),
            ("username", self.identity),
            ("target", DEFAULT),
        ])
    }

    async fn proxy(
        &self,
        path: OwnedObjectPath,
        interface: &'static str,
    ) -> zbus::Result<Proxy<'static>> {
        Proxy::new(self.service.connection(), BUS, path, interface).await
    }

    async fn prompt(&self, path: OwnedObjectPath) -> zbus::Result<OwnedVariant> {
        let prompt = self.proxy(path, "org.freedesktop.Secret.Prompt").await?;
        // Subscribe first: a prompt may complete before Prompt returns.
        let mut completed = prompt.receive_signal("Completed").await?;
        prompt.call::<_, _, ()>("Prompt", &("",)).await?;
        let signal = completed.next().await.ok_or(zbus::Error::InvalidReply)?;
        let (dismissed, result): (bool, OwnedVariant) = signal.body().deserialize()?;
        if dismissed {
            return Err(zbus::fdo::Error::AccessDenied("Prompt dismissed".into()).into());
        }
        Ok(result)
    }

    async fn created(
        &self,
        (path, prompt): (OwnedObjectPath, OwnedObjectPath),
    ) -> zbus::Result<OwnedObjectPath> {
        let path = if prompt.as_str() == "/" {
            path
        } else {
            self.prompt(prompt).await?.try_into()?
        };
        if path.as_str() == "/" {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(path)
    }

    async fn unlock(&self, path: &ObjectPath<'_>) -> zbus::Result<()> {
        let (mut unlocked, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = self
            .service
            .call("Unlock", &(std::slice::from_ref(path),))
            .await?;
        if prompt.as_str() != "/" {
            unlocked = self.prompt(prompt).await?.try_into()?;
        }
        if unlocked.is_empty() {
            return Err(zbus::fdo::Error::AccessDenied("Keyring locked".into()).into());
        }
        Ok(())
    }

    async fn item(&self) -> Result<Proxy<'static>> {
        // Search across collections, including locked matches. Only a successful
        // empty search permits creating a key; duplicates must not be replaced.
        let (mut unlocked, mut locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = self
            .service
            .call("SearchItems", &(self.attributes(),))
            .await
            .map_err(storage_error)?;
        let path = match (unlocked.len(), locked.len()) {
            (0, 0) => return Err(Error::NoEntry),
            (1, 0) => unlocked.pop().unwrap(),
            (0, 1) => {
                let path = locked.pop().unwrap();
                self.unlock(&path).await.map_err(storage_error)?;
                path
            }
            _ => return Err(Error::Ambiguous(Vec::new())),
        };
        self.proxy(path, "org.freedesktop.Secret.Item")
            .await
            .map_err(storage_error)
    }

    async fn default_collection(&self) -> zbus::Result<Proxy<'static>> {
        let mut path: OwnedObjectPath = self.service.call("ReadAlias", &(DEFAULT,)).await?;
        if path.as_str() == "/" {
            let properties = HashMap::from([(
                "org.freedesktop.Secret.Collection.Label",
                Variant::from(DEFAULT),
            )]);
            let reply = self
                .service
                .call("CreateCollection", &(properties, DEFAULT))
                .await?;
            path = self.created(reply).await?;
        }
        let collection = self
            .proxy(path, "org.freedesktop.Secret.Collection")
            .await?;
        if collection.get_property::<bool>("Locked").await? {
            self.unlock(collection.path()).await?;
        }
        Ok(collection)
    }

    async fn write(&self, item: Option<Proxy<'_>>, bytes: &[u8]) -> zbus::Result<()> {
        let secret = (&self.path, &[] as &[u8], bytes, "application/octet-stream");
        if let Some(item) = item {
            return item.call("SetSecret", &(secret,)).await;
        }
        let collection = self.default_collection().await?;
        let label = format!("keyring:{}@{SERVICE}", self.identity);
        let properties = HashMap::from([
            ("org.freedesktop.Secret.Item.Label", Variant::from(label)),
            (
                "org.freedesktop.Secret.Item.Attributes",
                Variant::from(self.attributes()),
            ),
        ]);
        let reply = collection
            .call("CreateItem", &(properties, secret, true))
            .await?;
        self.created(reply).await?;
        Ok(())
    }
}

impl Credential for Session<'_> {
    fn get_secret(&self) -> Result<Vec<u8>> {
        block_on(async {
            let item = self.item().await?;
            let reply = item
                .call_method("GetSecret", &(&self.path,))
                .await
                .map_err(storage_error)?;
            let body = reply.body();
            let (path, parameters, bytes, _): (ObjectPath<'_>, &[u8], &[u8], &str) =
                body.deserialize().map_err(storage_error)?;
            if path != *self.path || !parameters.is_empty() {
                return Err(storage_error(zbus::Error::InvalidReply));
            }
            Ok(bytes.to_vec())
        })
    }

    fn set_secret(&self, bytes: &[u8]) -> Result<()> {
        block_on(async {
            let item = match self.item().await {
                Ok(item) => Some(item),
                Err(Error::NoEntry) => None,
                Err(error) => return Err(error),
            };
            self.write(item, bytes).await.map_err(storage_error)
        })
    }

    fn delete_credential(&self) -> Result<()> {
        block_on(async {
            let item = self.item().await?;
            let prompt: OwnedObjectPath = item.call("Delete", &()).await.map_err(storage_error)?;
            if prompt.as_str() != "/" {
                self.prompt(prompt).await.map_err(storage_error)?;
            }
            Ok(())
        })
    }
}

fn storage_error(error: zbus::Error) -> Error {
    match &error {
        zbus::Error::FDO(e) if matches!(**e, zbus::fdo::Error::AccessDenied(_)) => {
            Error::NoStorageAccess(Box::new(error))
        }
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.Secret.Error.IsLocked" =>
        {
            Error::NoStorageAccess(Box::new(error))
        }
        _ => Error::PlatformFailure(Box::new(error)),
    }
}
