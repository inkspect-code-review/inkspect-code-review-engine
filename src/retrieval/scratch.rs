//! Keep changed source out of the heap between discovery and embedding. An
//! unlinked scratch file lets us verify the whole input budget before sending
//! the first paid batch, even when the repository has no existing index.
use crate::error::{err, Code, EngineError, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Seek, Write};
use std::marker::PhantomData;

pub(super) struct ScratchRecords<T>(BufWriter<File>, PhantomData<T>);

fn scratch_error() -> EngineError {
    err(Code::Internal, "index scratch file unavailable")
}

impl<T: Serialize + DeserializeOwned> ScratchRecords<T> {
    pub(super) fn new() -> Result<Self> {
        Ok(Self(
            BufWriter::new(tempfile::tempfile().map_err(|_| scratch_error())?),
            PhantomData,
        ))
    }

    pub(super) fn write(&mut self, items: &[T]) -> Result<()> {
        for item in items {
            serde_json::to_writer(&mut self.0, item).map_err(|_| scratch_error())?;
            self.0.write_all(b"\n").map_err(|_| scratch_error())?;
        }
        Ok(())
    }

    pub(super) fn records(self) -> Result<impl Iterator<Item = Result<T>>> {
        let mut file = self.0.into_inner().map_err(|_| scratch_error())?;
        file.rewind().map_err(|_| scratch_error())?;
        Ok(serde_json::Deserializer::from_reader(BufReader::new(file))
            .into_iter::<T>()
            .map(|record| record.map_err(|_| scratch_error())))
    }
}
