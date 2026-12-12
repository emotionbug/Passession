use sha2::{Digest, Sha256};

/// Stream files and serialized JSON directly into the digest without staging them.
pub(crate) struct DigestWriter<'a>(pub &'a mut Sha256);

impl std::io::Write for DigestWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
