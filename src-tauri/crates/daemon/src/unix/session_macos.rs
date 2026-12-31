use std::os::unix::fs::MetadataExt;

pub async fn has_login_session(id: u32) -> std::io::Result<bool> {
    Ok(std::fs::metadata("/dev/console")?.uid() == id)
}
