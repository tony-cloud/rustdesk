use super::*;

/// An absolute acknowledgement grants the next 32 nonempty blocks.
const WINDOW_BLOCKS: u64 = 32;

#[derive(Debug, Default)]
pub struct ReadWindow {
    sent: u64,
    end: u64,
}

impl ReadWindow {
    pub fn grant(&mut self, written: u64) -> ResultType<bool> {
        if written != self.end {
            if written < self.end && written % WINDOW_BLOCKS == 0 {
                return Ok(false);
            }
            bail!("Invalid read window");
        }
        if self.sent != written {
            bail!("Unsent read window");
        }
        self.end = written
            .checked_add(WINDOW_BLOCKS)
            .ok_or(anyhow!("Read window overflow"))?;
        Ok(true)
    }

    pub fn available(&self) -> bool {
        self.sent < self.end
    }

    pub fn charge(&mut self) -> ResultType<()> {
        if !self.available() {
            bail!("Read window exhausted");
        }
        self.sent += 1;
        Ok(())
    }
}

impl TransferJob {
    pub async fn new_windowed_read(
        id: i32,
        path: String,
        include_hidden: bool,
    ) -> ResultType<Self> {
        validate_fs_path_argument(&path, "file path")?;
        let mut job = Self {
            id,
            data_source: DataSource::FilePath(PathBuf::from(&path)),
            show_hidden: include_hidden,
            is_remote: true,
            read_window: Some(ReadWindow::default()),
            ..Default::default()
        };
        #[cfg(any(target_os = "android", all(test, unix)))]
        if job.is_document() {
            let mut entry = tokio::task::spawn_blocking(move || android::stat(&path))
                .await??
                .filter(|entry| entry.entry_type.enum_value() == Ok(FileType::File))
                .ok_or(anyhow!("Expected one regular file"))?;
            entry.name.clear();
            job.files.push(entry);
            job.open_document_stream().await?;
            job.total_size = job.files[0].size;
            return Ok(job);
        }
        if !tokio::fs::symlink_metadata(&path).await?.is_file() {
            bail!("Expected one regular file");
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        #[cfg(windows)]
        options.custom_flags(winapi::um::winbase::FILE_FLAG_OPEN_REPARSE_POINT);
        let file = options.open(&path).await?;
        let meta = file.metadata().await?;
        if !meta.is_file() {
            bail!("Expected one regular file");
        }
        #[cfg(windows)]
        if meta.file_attributes() & winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!("Expected one regular file");
        }
        // The header describes the same open handle used for every block.
        job.total_size = meta.len();
        job.files.push(FileEntry {
            entry_type: FileType::File.into(),
            size: meta.len(),
            modified_time: meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_secs()),
            ..Default::default()
        });
        job.data_stream = Some(DataStream::FileStream(file));
        Ok(job)
    }

    pub fn read_eligible(&self) -> bool {
        self.read_window.as_ref().map_or(true, |window| {
            window.available() || self.file_num as usize >= self.files.len()
        })
    }
}
