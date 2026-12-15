pub(super) fn emit_transfer(app: &AppHandle, payload: SftpTransferPayload) {
    let _ = app.emit_to("main", SFTP_TRANSFER_EVENT, payload);
}

pub(super) struct TransferReporter<'a> {
    app: &'a AppHandle,
    session_id: &'a str,
    transfer_id: &'a str,
    direction: &'static str,
    file_name: String,
    total_bytes: u64,
    last_running_emit: Cell<Option<Instant>>,
}

impl<'a> TransferReporter<'a> {
    pub(super) fn new(
        app: &'a AppHandle,
        session_id: &'a str,
        transfer_id: &'a str,
        direction: &'static str,
        path: &Path,
        total_bytes: u64,
    ) -> Self {
        Self {
            app,
            session_id,
            transfer_id,
            direction,
            file_name: path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            total_bytes,
            last_running_emit: Cell::new(None),
        }
    }

    pub(super) fn emit(&self, transferred_bytes: u64, status: &'static str, error: Option<String>) {
        emit_transfer(
            self.app,
            SftpTransferPayload {
                session_id: self.session_id.to_string(),
                transfer_id: self.transfer_id.to_string(),
                direction: self.direction,
                file_name: self.file_name.clone(),
                transferred_bytes,
                total_bytes: self.total_bytes,
                status,
                error,
            },
        );
    }

    pub(super) fn running(&self, transferred_bytes: u64) {
        let now = Instant::now();
        let should_emit = should_emit_running_progress(
            self.last_running_emit.get(),
            now,
            transferred_bytes,
            self.total_bytes,
        );
        if should_emit {
            self.last_running_emit.set(Some(now));
            self.emit(transferred_bytes, "running", None);
        }
    }

    pub(super) fn completed(&self, transferred_bytes: u64) {
        self.emit(transferred_bytes, "completed", None);
    }

    pub(super) fn paused(&self, transferred_bytes: u64) {
        self.last_running_emit.set(None);
        self.emit(transferred_bytes, "paused", None);
    }

    pub(super) fn waiting(&self, transferred_bytes: u64) {
        self.last_running_emit.set(None);
        self.emit(transferred_bytes, "waiting", None);
    }

    pub(super) fn cancelled(&self) {
        self.emit(0, "cancelled", None);
    }

    pub(super) fn failed(&self, error: &str) {
        self.emit(0, "failed", Some(error.to_string()));
    }
}

fn should_emit_running_progress(
    last_emit: Option<Instant>,
    now: Instant,
    transferred_bytes: u64,
    total_bytes: u64,
) -> bool {
    last_emit.is_none_or(|last| now.duration_since(last) >= TRANSFER_PROGRESS_INTERVAL)
        || transferred_bytes >= total_bytes
}

pub(super) fn wait_for_transfer(
    control: &TransferControl,
    reporter: &TransferReporter<'_>,
    transferred_bytes: u64,
) -> Result<(), String> {
    if control.cancelled.load(Ordering::Acquire) {
        return Err(TRANSFER_CANCELLED_ERROR.to_string());
    }
    let mut paused = control
        .paused
        .lock()
        .map_err(|_| "传输任务状态不可用".to_string())?;
    if !*paused {
        return Ok(());
    }

    reporter.paused(transferred_bytes);
    while *paused && !control.cancelled.load(Ordering::Acquire) {
        paused = control
            .wake
            .wait(paused)
            .map_err(|_| "传输任务状态不可用".to_string())?;
    }
    if control.cancelled.load(Ordering::Acquire) {
        return Err(TRANSFER_CANCELLED_ERROR.to_string());
    }
    reporter.running(transferred_bytes);
    Ok(())
}

pub(super) struct TransferTaskContext<'a> {
    pub(super) app: &'a AppHandle,
    pub(super) session_id: &'a str,
    pub(super) control: &'a TransferControl,
    pub(super) transfer_id: &'a str,
    pub(super) local_path: &'a str,
    pub(super) remote_path: &'a str,
    pub(super) overwrite: bool,
}

struct NonblockingSessionGuard<'a> {
    session: &'a Session,
}

impl<'a> NonblockingSessionGuard<'a> {
    fn new(session: &'a Session) -> Self {
        session.set_blocking(false);
        Self { session }
    }
}

impl Drop for NonblockingSessionGuard<'_> {
    fn drop(&mut self) {
        self.session.set_blocking(true);
    }
}

struct TransferSocketWaiter {
    poller: Poller,
    events: Events,
    socket: TcpStream,
}

impl TransferSocketWaiter {
    fn new(socket: TcpStream) -> Result<Self, String> {
        let poller =
            Poller::new().map_err(|error| format!("无法初始化上传 socket 等待器：{error}"))?;
        unsafe {
            poller
                .add(&socket, Event::none(1))
                .map_err(|error| format!("无法监听上传 socket：{error}"))?;
        }
        Ok(Self {
            poller,
            events: Events::new(),
            socket,
        })
    }

    fn wait(&mut self, directions: BlockDirections) -> Result<(), String> {
        let interest = match directions {
            BlockDirections::Inbound => Event::readable(1),
            BlockDirections::Outbound => Event::writable(1),
            BlockDirections::Both => Event::all(1),
            BlockDirections::None => {
                thread::sleep(TRANSFER_UNDIRECTED_RETRY_DELAY);
                return Ok(());
            }
        };
        self.poller
            .modify(&self.socket, interest)
            .map_err(|error| format!("无法更新上传 socket 监听状态：{error}"))?;
        self.events.clear();
        self.poller
            .wait(&mut self.events, Some(TRANSFER_SOCKET_WAIT))
            .map_err(|error| format!("等待上传 socket 就绪失败：{error}"))?;
        Ok(())
    }
}

impl Drop for TransferSocketWaiter {
    fn drop(&mut self) {
        let _ = self.poller.delete(&self.socket);
    }
}

fn verified_upload_resume_offset(
    sftp: &Sftp,
    source: &mut LocalFile,
    temporary_path: &Path,
    total: u64,
) -> Result<u64, String> {
    if !remote_exists(sftp, temporary_path) {
        source
            .seek(SeekFrom::Start(0))
            .map_err(|error| format!("无法重置本地上传文件：{error}"))?;
        return Ok(0);
    }
    let stat = sftp
        .lstat(temporary_path)
        .map_err(|error| format!("无法读取未完成上传文件：{error}"))?;
    if stat.is_dir() {
        return Err("远程上传临时路径被目录占用".to_string());
    }
    let remote_size = stat.size.unwrap_or(0);
    if remote_size == 0 {
        source
            .seek(SeekFrom::Start(0))
            .map_err(|error| format!("无法重置本地上传文件：{error}"))?;
        return Ok(0);
    }
    if remote_size > total {
        sftp.unlink(temporary_path)
            .map_err(|error| format!("无法清理无效的未完成上传文件：{error}"))?;
        source
            .seek(SeekFrom::Start(0))
            .map_err(|error| format!("无法重置本地上传文件：{error}"))?;
        return Ok(0);
    }

    // A retry uses the same transfer id. Compare the trailing block before
    // resuming so a locally changed file cannot be appended to stale data.
    let verify_size = remote_size.min(UPLOAD_BUFFER_SIZE as u64) as usize;
    let verify_start = remote_size - verify_size as u64;
    let mut local_tail = vec![0_u8; verify_size];
    source
        .seek(SeekFrom::Start(verify_start))
        .and_then(|_| source.read_exact(&mut local_tail))
        .map_err(|error| format!("无法校验本地续传数据：{error}"))?;
    let mut remote = sftp
        .open(temporary_path)
        .map_err(|error| format!("无法打开未完成上传文件：{error}"))?;
    let mut remote_tail = vec![0_u8; verify_size];
    remote
        .seek(SeekFrom::Start(verify_start))
        .and_then(|_| remote.read_exact(&mut remote_tail))
        .map_err(|error| format!("无法校验远程续传数据：{error}"))?;
    drop(remote);
    if local_tail != remote_tail {
        sftp.unlink(temporary_path)
            .map_err(|error| format!("无法清理不匹配的未完成上传文件：{error}"))?;
        source
            .seek(SeekFrom::Start(0))
            .map_err(|error| format!("无法重置本地上传文件：{error}"))?;
        return Ok(0);
    }
    source
        .seek(SeekFrom::Start(remote_size))
        .map_err(|error| format!("无法定位本地续传位置：{error}"))?;
    Ok(remote_size)
}

fn write_upload_buffer(
    session: &Session,
    socket_waiter: &mut TransferSocketWaiter,
    target: &mut ssh2::File,
    buffer: &[u8],
    task: &TransferTaskContext<'_>,
    reporter: &TransferReporter<'_>,
    transferred: &mut u64,
) -> Result<(), String> {
    let mut offset = 0;
    let mut last_progress = Instant::now();
    let mut waiting_reported = false;
    while offset < buffer.len() {
        wait_for_transfer(task.control, reporter, *transferred)?;
        match target.write(&buffer[offset..]) {
            Ok(0) => {}
            Ok(written) => {
                offset += written;
                *transferred += written as u64;
                last_progress = Instant::now();
                waiting_reported = false;
                reporter.running(*transferred);
                continue;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => return Err(format!("写入远程文件失败：{error}")),
        }

        let stalled_for = last_progress.elapsed();
        if stalled_for >= TRANSFER_IDLE_TIMEOUT {
            return Err(format!(
                "上传连续 {} 秒无进度，可能是网络中断或远程磁盘响应缓慢，可重试并继续上传",
                TRANSFER_IDLE_TIMEOUT.as_secs()
            ));
        }
        if !waiting_reported && stalled_for >= TRANSFER_WAITING_NOTICE {
            reporter.waiting(*transferred);
            waiting_reported = true;
        }
        socket_waiter.wait(session.block_directions())?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_scp_upload(
    session: &Session,
    socket_waiter: &mut TransferSocketWaiter,
    channel: &mut ssh2::Channel,
    source: &mut LocalFile,
    total: u64,
    task: &TransferTaskContext<'_>,
    reporter: &TransferReporter<'_>,
    transferred: &mut u64,
) -> Result<(), String> {
    let mut buffer = vec![0_u8; UPLOAD_BUFFER_SIZE];
    let mut last_progress = Instant::now();
    let mut waiting_reported = false;
    while *transferred < total {
        wait_for_transfer(task.control, reporter, *transferred)?;
        let size = source
            .read(&mut buffer)
            .map_err(|error| format!("读取本地文件失败：{error}"))?;
        if size == 0 {
            return Err(format!(
                "本地文件在上传过程中提前结束（已读取 {} / {} 字节）",
                *transferred, total
            ));
        }

        let mut offset = 0;
        while offset < size {
            wait_for_transfer(task.control, reporter, *transferred)?;
            match channel.write(&buffer[offset..size]) {
                Ok(0) => {}
                Ok(written) => {
                    offset += written;
                    *transferred += written as u64;
                    last_progress = Instant::now();
                    waiting_reported = false;
                    reporter.running(*transferred);
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(format!("写入远程文件失败：{error}")),
            }

            let stalled_for = last_progress.elapsed();
            if stalled_for >= TRANSFER_IDLE_TIMEOUT {
                return Err(format!(
                    "上传连续 {} 秒无进度，可能是网络中断或远程磁盘响应缓慢，可重试并继续上传",
                    TRANSFER_IDLE_TIMEOUT.as_secs()
                ));
            }
            if !waiting_reported && stalled_for >= TRANSFER_WAITING_NOTICE {
                reporter.waiting(*transferred);
                waiting_reported = true;
            }
            socket_waiter.wait(session.block_directions())?;
        }
    }
    Ok(())
}

fn finish_scp_upload(channel: &mut ssh2::Channel) -> Result<(), String> {
    channel
        .send_eof()
        .map_err(|error| format!("无法结束远程上传：{error}"))?;
    channel
        .wait_eof()
        .map_err(|error| format!("等待远程上传结束失败：{error}"))?;
    channel
        .wait_close()
        .map_err(|error| format!("等待远程上传通道关闭失败：{error}"))
}

fn upload_target_stat(sftp: &Sftp, path: &Path) -> Result<Option<FileStat>, String> {
    match sftp.lstat(path).map_err(std::io::Error::from) {
        Ok(stat) => Ok(Some(stat)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("无法读取远程目标属性：{error}")),
    }
}

pub(super) fn upload_file(
    session: &Session,
    readiness_socket: TcpStream,
    sftp: &Sftp,
    task: &TransferTaskContext<'_>,
) -> Result<(), String> {
    let local_path = Path::new(task.local_path);
    let remote_path_text = normalize_remote_operation_path(task.remote_path)?;
    let remote_path = Path::new(&remote_path_text);
    let metadata = local_path
        .metadata()
        .map_err(|error| format!("无法读取本地文件信息：{error}"))?;
    if !metadata.is_file() {
        return Err("当前仅支持上传文件".to_string());
    }
    let total = metadata.len();
    let replacing = upload_target_stat(sftp, remote_path)?.is_some();
    if replacing && !task.overwrite {
        return Err("远程目标已存在，需要确认覆盖".to_string());
    }
    // Start new overwrite parts with private permissions until verified.
    let upload_mode = if replacing { 0o600 } else { 0o644 };
    let temporary_path = remote_upload_temporary_path(&remote_path_text, task.transfer_id)?;
    let temporary_exists = remote_exists(sftp, &temporary_path);

    let reporter = TransferReporter::new(
        task.app,
        task.session_id,
        task.transfer_id,
        "upload",
        local_path,
        total,
    );
    let mut transferred = 0_u64;
    let result = (|| -> Result<(), String> {
        let mut source =
            LocalFile::open(local_path).map_err(|error| format!("无法打开本地文件：{error}"))?;
        transferred = verified_upload_resume_offset(sftp, &mut source, &temporary_path, total)?;
        reporter.running(transferred);
        if transferred == total {
            return replace_remote_upload_file(
                sftp,
                &temporary_path,
                remote_path,
                task.overwrite,
                task.transfer_id,
            );
        }

        // Fresh uploads use SCP's streaming channel. It avoids the per-write
        // SFTP request/response path while keeping the same temporary path
        // and atomic promotion. Existing parts stay on SFTP for resume.
        if transferred == 0 && !temporary_exists {
            if let Ok(scp_socket) = readiness_socket.try_clone() {
                if let Ok(mut channel) = session.scp_send(&temporary_path, upload_mode, total, None)
                {
                    let nonblocking = NonblockingSessionGuard::new(session);
                    let mut socket_waiter = TransferSocketWaiter::new(scp_socket)?;
                    let upload_result = write_scp_upload(
                        session,
                        &mut socket_waiter,
                        &mut channel,
                        &mut source,
                        total,
                        task,
                        &reporter,
                        &mut transferred,
                    );
                    drop(nonblocking);
                    let scp_result = upload_result.and_then(|_| finish_scp_upload(&mut channel));
                    if scp_result.is_ok() {
                        return replace_remote_upload_file(
                            sftp,
                            &temporary_path,
                            remote_path,
                            task.overwrite,
                            task.transfer_id,
                        );
                    }
                    if matches!(scp_result, Err(ref error) if error == TRANSFER_CANCELLED_ERROR) {
                        return Err(TRANSFER_CANCELLED_ERROR.to_string());
                    }

                    // Some SFTP-only servers accept the SCP channel before
                    // rejecting its command. Re-check the partial file and
                    // continue through the resumable SFTP path in that case.
                    transferred =
                        verified_upload_resume_offset(sftp, &mut source, &temporary_path, total)?;
                    if transferred == total {
                        return replace_remote_upload_file(
                            sftp,
                            &temporary_path,
                            remote_path,
                            task.overwrite,
                            task.transfer_id,
                        );
                    }
                }
            }
        }

        let mut target = if transferred == 0 {
            sftp.open_mode(
                &temporary_path,
                OpenFlags::WRITE | OpenFlags::TRUNCATE,
                upload_mode,
                OpenType::File,
            )
            .map_err(|error| format!("无法创建远程临时文件：{error}"))?
        } else {
            let mut target = sftp
                .open_mode(
                    &temporary_path,
                    OpenFlags::WRITE | OpenFlags::CREATE,
                    upload_mode,
                    OpenType::File,
                )
                .map_err(|error| format!("无法打开未完成上传文件：{error}"))?;
            target
                .seek(SeekFrom::Start(transferred))
                .map_err(|error| format!("无法定位远程续传位置：{error}"))?;
            target
        };
        let nonblocking = NonblockingSessionGuard::new(session);
        let mut socket_waiter = TransferSocketWaiter::new(readiness_socket)?;
        let mut buffer = vec![0_u8; UPLOAD_BUFFER_SIZE];
        loop {
            wait_for_transfer(task.control, &reporter, transferred)?;
            let size = source
                .read(&mut buffer)
                .map_err(|error| format!("读取本地文件失败：{error}"))?;
            if size == 0 {
                break;
            }
            write_upload_buffer(
                session,
                &mut socket_waiter,
                &mut target,
                &buffer[..size],
                task,
                &reporter,
                &mut transferred,
            )?;
        }
        wait_for_transfer(task.control, &reporter, transferred)?;
        drop(nonblocking);
        target
            .flush()
            .map_err(|error| format!("刷新远程文件失败：{error}"))?;
        drop(target);
        replace_remote_upload_file(
            sftp,
            &temporary_path,
            remote_path,
            task.overwrite,
            task.transfer_id,
        )
    })();
    if let Err(error) = result {
        // Keep a non-empty part for retry. The next attempt verifies its
        // trailing block before resuming, so this does not depend on
        // server-specific timeout or disconnect error messages.
        if error == TRANSFER_CANCELLED_ERROR || transferred == 0 {
            let _ = sftp.unlink(&temporary_path);
        }
        return Err(error);
    }
    reporter.completed(transferred);
    Ok(())
}

/// Both uploads and editor saves must finish this check before moving the
/// original file aside. Some servers acknowledge changes without applying them.
pub(super) fn inherit_replaced_file_attributes(
    sftp: &Sftp,
    original: &FileStat,
    replacement: &Path,
) -> Result<(), String> {
    sync_replacement_attributes(
        original,
        || sftp.lstat(replacement),
        |attributes| sftp.setstat(replacement, attributes),
    )
}

fn sync_replacement_attributes(
    original: &FileStat,
    mut read: impl FnMut() -> Result<FileStat, ssh2::Error>,
    mut write: impl FnMut(FileStat) -> Result<(), ssh2::Error>,
) -> Result<(), String> {
    let (Some(uid), Some(gid), Some(mode)) = (original.uid, original.gid, original.perm) else {
        return Err("原文件的用户、用户组或权限信息不完整，已取消覆盖".to_string());
    };
    let current = read().map_err(|error| format!("无法读取远程临时文件属性：{error}"))?;
    if !original.is_file() || !current.is_file() {
        return Err("仅支持替换普通文件".to_string());
    }
    let same_owner = |stat: &FileStat| stat.uid == Some(uid) && stat.gid == Some(gid);
    let permissions = mode & 0o7777;
    let same_mode = |stat: &FileStat| stat.perm.map(|p| p & 0o7777) == Some(permissions);
    if same_owner(&current) && same_mode(&current) {
        return Ok(());
    }

    // Avoid unnecessary chown requests, and apply the mode last because
    // changing ownership can clear the setuid/setgid bits.
    if !same_owner(&current) {
        write(owner_attributes(original, Some(uid), Some(gid))?)
            .map_err(|error| format!("无法保留远程文件的用户和用户组：{error}"))?;
    }
    write(FileStat {
        size: None,
        uid: None,
        gid: None,
        perm: Some(permissions),
        atime: None,
        mtime: None,
    })
    .map_err(|error| format!("无法保留远程文件权限：{error}"))?;
    let actual = read().map_err(|error| format!("无法核对远程临时文件属性：{error}"))?;
    if !actual.is_file() || !same_owner(&actual) || !same_mode(&actual) {
        return Err("远程临时文件的用户、用户组或权限与原文件不一致，已取消覆盖".to_string());
    }
    Ok(())
}

pub(super) fn replace_remote_upload_file(
    sftp: &Sftp,
    temporary_path: &Path,
    remote_path: &Path,
    overwrite: bool,
    transfer_id: &str,
) -> Result<(), String> {
    let remote_path_text = remote_path_text(remote_path);
    let backup_path = remote_upload_temporary_path(
        &remote_path_text,
        &format!("{transfer_id}-overwrite-backup"),
    )?;

    // A retry may follow a process interruption after the original file was
    // moved aside but before the temporary upload was promoted.
    let mut target = upload_target_stat(sftp, remote_path)?;
    if target.is_none() && upload_target_stat(sftp, &backup_path)?.is_some() {
        sftp.rename(&backup_path, remote_path, Some(RenameFlags::empty()))
            .map_err(|error| {
                format!(
                    "检测到未完成的覆盖操作，但无法从 {} 恢复原文件：{error}",
                    backup_path.display()
                )
            })?;
        target = upload_target_stat(sftp, remote_path)?;
    }

    let Some(target) = target else {
        return sftp
            .rename(temporary_path, remote_path, Some(RenameFlags::empty()))
            .map_err(|error| format!("无法保存上传文件：{error}"));
    };
    if target.is_dir() {
        return Err("无法用文件覆盖同名目录".to_string());
    }
    if !overwrite {
        return Err("远程目标已存在，需要确认覆盖".to_string());
    }

    // For a symlink the attributes that matter are the target's.
    let original = if target.file_type().is_symlink() {
        sftp.stat(remote_path)
            .map_err(|error| format!("无法读取远程链接目标属性：{error}"))?
    } else {
        target
    };
    if let Err(error) = inherit_replaced_file_attributes(sftp, &original, temporary_path) {
        // A partially applied ownership change makes this part unsafe to reuse.
        sftp.unlink(temporary_path)
            .map_err(|cleanup| format!("{error}；无法清理上传临时文件：{cleanup}"))?;
        return Err(error);
    }

    if remote_exists(sftp, &backup_path) {
        sftp.unlink(&backup_path)
            .map_err(|error| format!("无法清理上次上传备份：{error}"))?;
    }
    sftp.rename(remote_path, &backup_path, Some(RenameFlags::empty()))
        .map_err(|error| format!("无法备份原远程文件：{error}"))?;

    if let Err(save_error) = sftp.rename(temporary_path, remote_path, Some(RenameFlags::empty())) {
        return match sftp.rename(&backup_path, remote_path, Some(RenameFlags::empty())) {
            Ok(()) => Err(format!("无法保存上传文件：{save_error}")),
            Err(restore_error) => Err(format!(
                "无法保存上传文件：{save_error}；原文件保留在 {}，自动恢复失败：{restore_error}",
                backup_path.display()
            )),
        };
    }

    // The uploaded file is already in place. A stale hidden backup should not
    // make the completed transfer look failed to the user.
    let _ = sftp.unlink(&backup_path);
    Ok(())
}

pub(super) fn remote_upload_temporary_path(
    remote_path: &str,
    transfer_id: &str,
) -> Result<PathBuf, String> {
    let remote_path = normalize_remote_operation_path(remote_path)?;
    let file_name =
        remote_file_name(&remote_path).ok_or_else(|| "上传目标缺少文件名".to_string())?;
    let safe_transfer_id: String = transfer_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .take(64)
        .collect();
    let safe_transfer_id = if safe_transfer_id.is_empty() {
        "transfer"
    } else {
        &safe_transfer_id
    };
    // Include the target name in a stable ASCII hash so different files in
    // the same directory also have distinct recovery and backup paths.
    let name_hash = file_name
        .bytes()
        .fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
    let temporary_name = format!(".fineshell-upload-{name_hash:016x}-{safe_transfer_id}.part");
    Ok(PathBuf::from(remote_sibling_path(
        &remote_path,
        &temporary_name,
    )?))
}

pub(super) fn download_file(sftp: &Sftp, task: &TransferTaskContext<'_>) -> Result<(), String> {
    let remote_path_text = normalize_remote_operation_path(task.remote_path)?;
    let remote_path = Path::new(&remote_path_text);
    let local_path = Path::new(task.local_path);
    if local_path.is_dir() {
        return Err("下载目标不能是文件夹".to_string());
    }
    if local_path.exists() && !task.overwrite {
        return Err("本地目标已存在，需要确认覆盖".to_string());
    }
    let parent = local_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!("下载目标目录不存在：{}", parent.display()));
    }
    let temporary_path = download_temporary_path(local_path, task.transfer_id)?;
    if temporary_path.exists() {
        fs::remove_file(&temporary_path)
            .map_err(|error| format!("无法清理上次未完成的下载文件：{error}"))?;
    }

    let total = sftp
        .stat(remote_path)
        .map_err(|error| format!("无法读取远程文件信息：{error}"))?
        .size
        .unwrap_or(0);
    let reporter = TransferReporter::new(
        task.app,
        task.session_id,
        task.transfer_id,
        "download",
        remote_path,
        total,
    );
    reporter.running(0);

    let mut source = sftp
        .open(remote_path)
        .map_err(|error| format!("无法打开远程文件：{error}"))?;
    let mut target = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary_path)
        .map_err(|error| {
            format!(
                "无法在所选目录“{}”创建临时下载文件：{error}",
                parent.display()
            )
        })?;
    let mut transferred = 0_u64;
    let result = (|| -> Result<(), String> {
        let mut buffer = vec![0_u8; TRANSFER_BUFFER_SIZE];
        loop {
            wait_for_transfer(task.control, &reporter, transferred)?;
            let size = source
                .read(&mut buffer)
                .map_err(|error| format!("读取远程文件失败：{error}"))?;
            if size == 0 {
                break;
            }
            target
                .write_all(&buffer[..size])
                .map_err(|error| format!("写入本地临时文件失败：{error}"))?;
            transferred += size as u64;
            reporter.running(transferred);
        }
        wait_for_transfer(task.control, &reporter, transferred)?;
        target
            .flush()
            .map_err(|error| format!("刷新本地临时文件失败：{error}"))?;
        drop(target);
        replace_download_file(&temporary_path, local_path, task.overwrite)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    reporter.completed(transferred);
    Ok(())
}

pub(super) fn download_temporary_path(
    local_path: &Path,
    transfer_id: &str,
) -> Result<PathBuf, String> {
    let file_name = local_path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "下载目标缺少文件名".to_string())?;
    let safe_transfer_id: String = transfer_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .take(64)
        .collect();
    let safe_transfer_id = if safe_transfer_id.is_empty() {
        "transfer"
    } else {
        &safe_transfer_id
    };
    let mut temporary_name = OsString::from(".");
    temporary_name.push(file_name);
    temporary_name.push(format!(".{safe_transfer_id}.part"));
    Ok(local_path.with_file_name(temporary_name))
}

pub(super) fn remote_archive_temporary_directory(transfer_id: &str) -> String {
    let safe_transfer_id: String = transfer_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .take(64)
        .collect();
    let safe_transfer_id = if safe_transfer_id.is_empty() {
        "transfer"
    } else {
        &safe_transfer_id
    };
    format!("/tmp/.fineshell-archive-{safe_transfer_id}")
}

pub(super) fn replace_download_file(
    temporary_path: &Path,
    local_path: &Path,
    overwrite: bool,
) -> Result<(), String> {
    if local_path.exists() && !overwrite {
        return Err("本地目标已存在，需要确认覆盖".to_string());
    }
    #[cfg(target_os = "windows")]
    if local_path.exists() {
        fs::remove_file(local_path).map_err(|error| format!("无法覆盖现有本地文件：{error}"))?;
    }
    fs::rename(temporary_path, local_path).map_err(|error| format!("无法保存下载文件：{error}"))
}
use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn file_stat(uid: u32, gid: u32, mode: u32) -> FileStat {
        FileStat {
            size: Some(42),
            uid: Some(uid),
            gid: Some(gid),
            perm: Some(0o100000 | mode),
            atime: None,
            mtime: None,
        }
    }

    #[test]
    fn rejects_denied_ownership_or_permission_changes() {
        let original = file_stat(1001, 1002, 0o755);
        for (uid, expected_error) in [(0, "用户和用户组"), (1001, "权限")] {
            let mut writes = 0;
            let error = sync_replacement_attributes(
                &original,
                || Ok(file_stat(uid, 1002, 0o600)),
                |_| {
                    writes += 1;
                    Err(ssh2::Error::new(ssh2::ErrorCode::SFTP(3), "denied"))
                },
            )
            .unwrap_err();
            assert!(error.contains(expected_error));
            assert_eq!(writes, 1);
        }
    }

    #[test]
    fn restores_owner_before_mode_and_verifies_both() {
        let original = file_stat(1001, 1002, 0o755);
        let mut stats = [file_stat(0, 0, 0o600), original.clone()].into_iter();
        let mut changes = Vec::new();
        sync_replacement_attributes(
            &original,
            || Ok(stats.next().unwrap()),
            |stat| {
                assert_eq!((stat.size, stat.atime, stat.mtime), (None, None, None));
                changes.push((stat.uid, stat.gid, stat.perm));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            changes,
            [(Some(1001), Some(1002), None), (None, None, Some(0o755))]
        );
        assert!(stats.next().is_none());
    }

    #[test]
    fn rejects_silently_ignored_changes_and_missing_attributes() {
        let original = file_stat(1001, 1002, 0o600);
        for unchanged in [
            file_stat(1001, 1002, 0o644),
            file_stat(1001, 0, 0o600),
            file_stat(0, 1002, 0o600),
        ] {
            assert!(
                sync_replacement_attributes(&original, || Ok(unchanged.clone()), |_| Ok(()))
                    .is_err()
            );
        }
        let incomplete = FileStat {
            gid: None,
            ..original.clone()
        };
        assert!(sync_replacement_attributes(
            &incomplete,
            || Ok(original.clone()),
            |_| panic!("missing metadata must stop replacement")
        )
        .is_err());
    }

    #[test]
    fn skips_setstat_when_the_temporary_file_already_matches() {
        let original = file_stat(1001, 1002, 0o600);
        sync_replacement_attributes(
            &original,
            || Ok(original.clone()),
            |_| panic!("unnecessary setstat"),
        )
        .unwrap();
    }

    #[test]
    fn throttles_intermediate_running_progress_events() {
        let now = Instant::now();
        assert!(should_emit_running_progress(None, now, 1, 100));
        assert!(!should_emit_running_progress(
            Some(now),
            now + TRANSFER_PROGRESS_INTERVAL / 2,
            50,
            100,
        ));
        assert!(should_emit_running_progress(
            Some(now),
            now + TRANSFER_PROGRESS_INTERVAL,
            50,
            100,
        ));
    }

    #[test]
    fn always_emits_final_running_progress() {
        let now = Instant::now();
        assert!(should_emit_running_progress(Some(now), now, 100, 100));
    }
}
