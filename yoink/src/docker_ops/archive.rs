//! The tar bodies of the Docker archive API (`/containers/{id}/archive`):
//! [`super::DockerOps::read_container_file`] and
//! [`super::DockerOps::write_container_file`] move one small file in or
//! out of a container with them.

use std::io::Read;

/// A tar archive with one regular file `name`, mode 0644, owned by
/// root. Docker extracts it into the target directory.
pub(super) fn pack_file(name: &str, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    let mtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    header.set_mtime(mtime);
    header.set_entry_type(tar::EntryType::Regular);
    let mut builder = tar::Builder::new(Vec::new());
    builder.append_data(&mut header, name, bytes)?;
    builder.into_inner()
}

/// The content of the first regular file in the tar archive `tar`.
/// `None` when the archive has no regular file, for example when the
/// path is a directory.
pub(super) fn unpack_file(tar: &[u8]) -> std::io::Result<Option<Vec<u8>>> {
    let mut archive = tar::Archive::new(tar);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_file() {
            let mut out = Vec::new();
            entry.read_to_end(&mut out)?;
            return Ok(Some(out));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packed_file_unpacks_to_the_same_bytes() {
        let tar = pack_file("state.json", b"{\"a\":1}").unwrap();
        assert_eq!(
            unpack_file(&tar).unwrap().as_deref(),
            Some(&b"{\"a\":1}"[..])
        );
    }

    #[test]
    fn an_archive_without_a_file_has_no_content() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        builder
            .append_data(&mut header, "dir/", std::io::empty())
            .unwrap();
        let tar = builder.into_inner().unwrap();
        assert_eq!(unpack_file(&tar).unwrap(), None);
    }
}
