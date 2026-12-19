use std::path::{Component, Path, PathBuf};

use crate::Url;
use crate::encoding::{Set, decode, encode};

impl Url {
    #[allow(clippy::result_unit_err)]
    pub fn from_file_path(path: impl AsRef<Path>) -> Result<Self, ()> {
        let path = path.as_ref();
        if !path.is_absolute() {
            return Err(());
        }
        let mut url = Self::new("file", path.as_os_str().len());
        let mut components = path.components();
        #[cfg(windows)]
        {
            use std::path::Prefix;
            let Some(Component::Prefix(prefix)) = components.next() else {
                return Err(());
            };
            match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    url.push_authority("").map_err(|_| ())?;
                    url.path_start = url.text.len();
                    url.text.push('/');
                    url.text.push(letter as char);
                    url.text.push(':');
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    url.push_authority(server.to_str().ok_or(())?)
                        .map_err(|_| ())?;
                    url.path_start = url.text.len();
                    url.text.push('/');
                    encode(
                        &mut url.text,
                        share.to_str().ok_or(())?.as_bytes(),
                        Set::FileSegment,
                    );
                }
                _ => return Err(()),
            }
        }
        #[cfg(not(windows))]
        {
            url.push_authority("").map_err(|_| ())?;
            url.path_start = url.text.len();
        }
        for part in &mut components {
            if part == Component::RootDir {
                continue;
            }
            #[cfg(unix)]
            let bytes = std::os::unix::ffi::OsStrExt::as_bytes(part.as_os_str());
            #[cfg(not(unix))]
            let bytes = part.as_os_str().to_str().ok_or(())?.as_bytes();
            url.text.push('/');
            encode(&mut url.text, bytes, Set::FileSegment);
        }
        if url.text.len() == url.path_start
            || (cfg!(windows) && url.text[url.path_start..].len() == 3 && url.text.ends_with(':'))
        {
            url.text.push('/');
        }
        url.push_suffix(None, None);
        Ok(url)
    }

    #[allow(clippy::result_unit_err)]
    pub fn to_file_path(&self) -> Result<PathBuf, ()> {
        let host = self.host_str().filter(|h| *h != "localhost");
        if !self.path().starts_with('/') {
            return Err(());
        }
        #[cfg(not(windows))]
        {
            if host.is_some() {
                return Err(());
            }
            let mut bytes = decode(self.path(), false).into_owned();
            if matches!(
                bytes.as_slice(),
                [.., b'a'..=b'z' | b'A'..=b'Z', b':' | b'|']
            ) {
                bytes.push(b'/');
            }
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                Ok(std::ffi::OsString::from_vec(bytes).into())
            }
            #[cfg(not(unix))]
            Ok(String::from_utf8(bytes).map_err(|_| ())?.into())
        }
        #[cfg(windows)]
        {
            let mut parts = self.path()[1..].split('/');
            let mut path = if let Some(host) = host {
                if self.scheme() != "file" {
                    return Err(());
                }
                format!(r"\\{host}")
            } else {
                let drive = decode(parts.next().ok_or(())?, false);
                let [letter, b':'] = *drive else {
                    return Err(());
                };
                if !letter.is_ascii_alphabetic() {
                    return Err(());
                }
                format!("{}:", letter as char)
            };
            for part in parts {
                path.push('\\');
                path.push_str(str::from_utf8(&decode(part, false)).map_err(|_| ())?);
            }
            Ok(path.into())
        }
    }
}
