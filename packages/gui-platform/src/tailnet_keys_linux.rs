//! Secret Service over the user's session bus. Require an encrypted DH session
//! for every operation; persistence and access control belong to the provider.

use super::{SERVICE, backend::Credential};
use futures_util::StreamExt as _;
use keyring_core::{Error, Result};
use std::collections::HashMap;
use zbus::{Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Proxy, Variant, block_on};

const BUS: &str = "org.freedesktop.secrets";
const DEFAULT: &str = "default";
const ALGORITHM: &str = "dh-ietf1024-sha256-aes128-cbc-pkcs7";

// The blocking worker holds STORE_LOCK across the entire operation. Each operation
// owns its connection, so disconnecting also closes its Secret Service session.
pub(super) struct Session<'a> {
    service: Proxy<'static>,
    path: OwnedObjectPath,
    key: crypto::SessionKey,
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
            let (exchange, public) = crypto::Exchange::start().map_err(crypto_error)?;
            let (peer, path): (OwnedVariant, OwnedObjectPath) = service
                .call(
                    "OpenSession",
                    &(ALGORITHM, Variant::from(public.as_slice())),
                )
                .await?;
            if path.as_str() == "/" {
                return Err(zbus::Error::InvalidReply);
            }
            let peer: Vec<u8> = peer.try_into()?;
            let key = exchange.finish(&peer).map_err(crypto_error)?;
            Ok(Self {
                service,
                path,
                key,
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
        let (context, ciphertext) = self.key.encrypt(bytes).map_err(crypto_error)?;
        let iv: &[u8] = (&context).try_into().map_err(crypto_error)?;
        let secret = (
            &self.path,
            iv,
            ciphertext.as_slice(),
            "application/octet-stream",
        );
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
            if path != *self.path {
                return Err(storage_error(zbus::Error::InvalidReply));
            }
            self.key
                .decrypt(parameters, bytes)
                .map_err(|error| storage_error(crypto_error(error)))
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

fn crypto_error(_: aws_lc_rs::error::Unspecified) -> zbus::Error {
    zbus::Error::Failure("Secret Service session encryption failed".into())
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

mod crypto {
    use aws_lc_rs::{
        cipher::{
            AES_128, AES_128_KEY_LEN, DecryptionContext, PaddedBlockDecryptingKey,
            PaddedBlockEncryptingKey, UnboundCipherKey,
        },
        error::Unspecified,
        hkdf,
    };
    use aws_lc_sys as lc;
    use std::{mem, ptr::null_mut};
    use zeroize::Zeroizing;

    // RFC 2409, second Oakley group. Both the client public key and the HKDF
    // input are unsigned big-endian integers left-padded to the modulus width.
    const PRIME: &[u8; 128] = b"\
        \xff\xff\xff\xff\xff\xff\xff\xff\xc9\x0f\xda\xa2\x21\x68\xc2\x34\
        \xc4\xc6\x62\x8b\x80\xdc\x1c\xd1\x29\x02\x4e\x08\x8a\x67\xcc\x74\
        \x02\x0b\xbe\xa6\x3b\x13\x9b\x22\x51\x4a\x08\x79\x8e\x34\x04\xdd\
        \xef\x95\x19\xb3\xcd\x3a\x43\x1b\x30\x2b\x0a\x6d\xf2\x5f\x14\x37\
        \x4f\xe1\x35\x6d\x6d\x51\xc2\x45\xe4\x85\xb5\x76\x62\x5e\x7e\xc6\
        \xf4\x4c\x42\xe9\xa6\x37\xed\x6b\x0b\xff\x5c\xb6\xf4\x06\xb7\xed\
        \xee\x38\x6b\xfb\x5a\x89\x9f\xa5\xae\x9f\x24\x11\x7c\x4b\x1f\xe6\
        \x49\x28\x66\x51\xec\xe6\x53\x81\xff\xff\xff\xff\xff\xff\xff\xff";

    struct BigNum(*mut lc::BIGNUM);

    impl BigNum {
        fn from_bytes(bytes: &[u8]) -> Result<Self, Unspecified> {
            // SAFETY: the slice is valid for its length; null requests a fresh BIGNUM.
            let n = unsafe { lc::BN_bin2bn(bytes.as_ptr(), bytes.len(), null_mut()) };
            if n.is_null() {
                return Err(Unspecified);
            }
            Ok(Self(n))
        }
    }

    impl Drop for BigNum {
        fn drop(&mut self) {
            // SAFETY: only owned BIGNUMs reach this destructor.
            unsafe { lc::BN_free(self.0) };
        }
    }

    pub(super) struct Exchange(*mut lc::DH);

    impl Drop for Exchange {
        fn drop(&mut self) {
            // SAFETY: sole owner. AWS-LC's DH_free uses BN_clear_free on the
            // private exponent and frees all the parameters transferred below.
            unsafe { lc::DH_free(self.0) };
        }
    }

    impl Exchange {
        pub(super) fn start() -> Result<(Self, [u8; PRIME.len()]), Unspecified> {
            let prime = BigNum::from_bytes(PRIME)?;
            let generator = BigNum::from_bytes(&[2])?;
            let mut public = [0; PRIME.len()];
            // SAFETY: DH_set0_pqg takes ownership only on success. The public
            // key borrows the live DH after successful key generation.
            unsafe {
                let dh = Self(lc::DH_new());
                if dh.0.is_null() || lc::DH_set0_pqg(dh.0, prime.0, null_mut(), generator.0) != 1 {
                    return Err(Unspecified);
                }
                mem::forget((prime, generator));
                if lc::DH_generate_key(dh.0) != 1
                    || lc::BN_bn2bin_padded(
                        public.as_mut_ptr(),
                        public.len(),
                        lc::DH_get0_pub_key(dh.0),
                    ) != 1
                {
                    return Err(Unspecified);
                }
                Ok((dh, public))
            }
        }

        pub(super) fn finish(self, peer: &[u8]) -> Result<SessionKey, Unspecified> {
            if peer.is_empty() || peer.len() > PRIME.len() {
                return Err(Unspecified);
            }
            let peer = BigNum::from_bytes(peer)?;
            let mut shared = Zeroizing::new([0; PRIME.len()]);
            // SAFETY: both inputs are live and the output has DH_size bytes
            // by construction. AWS-LC validates the peer before exponentiation.
            let len = unsafe { lc::DH_compute_key_padded(shared.as_mut_ptr(), peer.0, self.0) };
            if len != shared.len() as i32 {
                return Err(Unspecified);
            }
            SessionKey::derive(&shared)
        }
    }

    pub(super) struct SessionKey(Zeroizing<[u8; AES_128_KEY_LEN]>);

    impl SessionKey {
        fn derive(shared: &[u8; PRIME.len()]) -> Result<Self, Unspecified> {
            let prk = hkdf::Salt::none(hkdf::HKDF_SHA256).extract(shared);
            let mut key = Zeroizing::new([0; AES_128_KEY_LEN]);
            prk.expand(&[], &AES_128)?.fill(&mut key[..])?;
            Ok(Self(key))
        }

        pub(super) fn encrypt(
            &self,
            plaintext: &[u8],
        ) -> Result<(DecryptionContext, Zeroizing<Vec<u8>>), Unspecified> {
            let key = UnboundCipherKey::new(&AES_128, &self.0[..])?;
            let cipher = PaddedBlockEncryptingKey::cbc_pkcs7(key)?;
            // Reserve the padding up front so no plaintext allocation is
            // abandoned by a reallocation. encrypt generates a fresh random IV.
            let mut buf = Zeroizing::new(Vec::with_capacity(plaintext.len() + AES_128.block_len()));
            buf.extend_from_slice(plaintext);
            let context = cipher.encrypt(&mut *buf)?;
            Ok((context, buf))
        }

        pub(super) fn decrypt(&self, iv: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, Unspecified> {
            let context = DecryptionContext::Iv128(iv.try_into()?);
            let key = UnboundCipherKey::new(&AES_128, &self.0[..])?;
            let cipher = PaddedBlockDecryptingKey::cbc_pkcs7(key)?;
            let mut buf = Zeroizing::new(ciphertext.to_vec());
            let len = cipher.decrypt(&mut buf, context)?.len();
            buf.truncate(len);
            // The credential caller takes over zeroization on success.
            Ok(mem::take(&mut *buf))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn decrypts_secret_service_6_crypto_rust_vector() {
            // secret-service 6.0.0 Keypair::derive_shared with private 9,
            // peer public 128, then encrypt bytes 0..32 with IV [0xa5; 16].
            let mut shared = [0; PRIME.len()];
            shared[120] = 0x80; // 128^9, padded to 128 bytes
            let key = SessionKey::derive(&shared).unwrap();
            let mut ciphertext = hex::decode(concat!(
                "d46f8080d421b452dc47328ac9e4c8a7",
                "3c2e4931b1544a1828721dd65a1c8b2d",
                "e4162c8732968b879e294cf93c2add95"
            ))
            .unwrap();
            let iv = [0xa5; 16];
            let plaintext = Zeroizing::new(key.decrypt(&iv, &ciphertext).unwrap());
            assert!(plaintext.iter().copied().eq(0..32));
            assert!(key.decrypt(&[], &ciphertext).is_err());
            ciphertext[31] ^= 0x10; // invalidate the last padding byte
            assert!(key.decrypt(&iv, &ciphertext).is_err());
        }
    }
}
