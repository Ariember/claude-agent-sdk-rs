//! Archive marks live outside the transcript and are never copied to forks or stores.

use std::{fs, io, path::Path};

use serde_json::json;

use super::{
    SessionInfo, SessionStore, TranscriptFile, is_link, read_sidecar, session_not_found,
    symlink_or_invalid_error, transcript,
};
use crate::{Error, Result};

const ARCHIVE_NAME: &str = "archived.json";
const MAX_ARCHIVE_BYTES: u64 = 4096;

impl SessionStore {
    /// Mark this local session as archived without changing its transcript.
    /// Listings still include the session. A later prompt clears its archived
    /// status, as does [`Self::unarchive_session`].
    pub fn archive_session(&self, session_id: &str, directory: Option<&Path>) -> Result<()> {
        self.set_archived(session_id, directory, true)
    }

    /// Set [`SessionInfo::archived`] to `Some(false)` for this local session.
    pub fn unarchive_session(&self, session_id: &str, directory: Option<&Path>) -> Result<()> {
        self.set_archived(session_id, directory, false)
    }

    fn set_archived(
        &self,
        session_id: &str,
        directory: Option<&Path>,
        archived: bool,
    ) -> Result<()> {
        let file = self
            .find(session_id, directory)?
            .ok_or_else(session_not_found)?;
        file.verify(self)?;
        let builder = &mut fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        if let Err(err) = builder.create(file.path.with_extension(""))
            && err.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(err.into());
        }
        let dir = self
            .session_dir(&file)?
            .ok_or_else(symlink_or_invalid_error)?;
        let path = dir.join(ARCHIVE_NAME);
        match fs::symlink_metadata(&path) {
            Ok(meta) if is_link(&meta) || !meta.is_file() => return Err(symlink_or_invalid_error()),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let record = json!({"archived": archived, "at": transcript::timestamp_now()?, "by": "sdk"});
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(temp.as_file_mut(), &record)?;
        temp.persist(path).map_err(|err| err.error)?;
        Ok(())
    }
}

impl TranscriptFile {
    pub(super) fn local_info(mut self, store: &SessionStore) -> Result<Option<SessionInfo>> {
        let Some(mut info) = self.info.take() else {
            return Ok(None);
        };
        if let Some(dir) = store.session_dir(&self)?
            && let Some(mark) = read_sidecar(
                &dir.join(ARCHIVE_NAME),
                &dir,
                ARCHIVE_NAME,
                MAX_ARCHIVE_BYTES,
            )?
        {
            let invalid = || Error::Protocol("invalid session archive record");
            let archived = mark["archived"].as_bool().ok_or_else(invalid)?;
            let at = mark["at"]
                .as_str()
                .and_then(transcript::parse_iso8601_millis)
                .ok_or_else(invalid)?;
            info.archived = Some(
                archived
                    && !self
                        .local
                        .prompted_since(&self.path, info.last_modified, at)?,
            );
        }
        Ok(Some(info))
    }
}
