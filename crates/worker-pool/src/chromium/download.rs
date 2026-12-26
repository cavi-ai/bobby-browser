//! Chromium click-and-wait download capture.

use super::*;

impl ChromiumWorker {
    pub(super) async fn capture_download(
        &self,
        page_id: &PageId,
        command: &ClickAndWaitForDownloadCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let page = self.page_handle(page_id).await?;
        if is_extension_page(&page).await {
            return Err(extension_page_refusal(&page, "download files from").await);
        }
        let browser = self.browser_handle().await?;
        let _front = self.bring_page_to_front(&page).await;
        let resolved = self
            .resolve_target(page_id, &page, &command.selector, command.target.as_ref())
            .await?;
        let mut frames = bounded_cmd(page_frames(&page, &browser)).await?;
        let behavior = SetDownloadBehaviorParams::builder()
            .behavior(SetDownloadBehaviorBehavior::AllowAndName)
            .download_path(self.download_dir.to_string_lossy())
            .events_enabled(true)
            .build()
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        bounded_cdp(browser.execute(behavior), command_failed).await?;
        // Browser-level events include downloads that start in a newly opened tab
        // before a CDP session attaches to it.
        let mut popups = bounded_cdp(
            browser.event_listener::<EventTargetCreated>(),
            command_failed,
        )
        .await?;
        let mut begins = bounded_cdp(
            browser.event_listener::<EventDownloadWillBegin>(),
            command_failed,
        )
        .await?;
        let mut progress = bounded_cdp(
            browser.event_listener::<EventDownloadProgress>(),
            command_failed,
        )
        .await?;
        let (begin, completed) =
            tokio::time::timeout(Duration::from_millis(command.timeout_ms), async {
                press(&page, &resolved).await?;
                let begin = loop {
                    tokio::select! {
                        biased;
                        created = popups.next() => {
                            let popup = &created.ok_or_else(|| {
                                driver_error(ErrorCode::BrowserCommandFailed, "target event stream closed")
                            })?.target_info;
                            if popup.r#type == "page"
                                && (popup.opener_id.as_ref() == Some(page.target_id())
                                    || popup.opener_frame_id.as_ref().is_some_and(|id| frames.contains(id)))
                            {
                                frames.insert(FrameId::new(popup.target_id.inner().clone()));
                            }
                        }
                        begin = begins.next() => {
                            let begin = begin.ok_or_else(|| {
                                driver_error(ErrorCode::BrowserCommandFailed, "download event stream closed")
                            })?;
                            if frames.contains(&begin.frame_id) {
                                break begin;
                            }
                        }
                    }
                };
                loop {
                    let event = progress.next().await.ok_or_else(|| {
                        driver_error(ErrorCode::BrowserCommandFailed, "download progress stream closed")
                    })?;
                    if event.guid != begin.guid {
                        continue;
                    }
                    match event.state {
                        DownloadProgressState::Completed => return Ok((begin, event)),
                        DownloadProgressState::Canceled => {
                            return Err(driver_error(
                                ErrorCode::BrowserCommandFailed,
                                "download was canceled",
                            ));
                        }
                        DownloadProgressState::InProgress => {}
                    }
                }
            })
            .await
            .map_err(|_| timeout_error(command.timeout_ms))??;

        uuid::Uuid::parse_str(&begin.guid)
            .map_err(|_| driver_error(ErrorCode::BrowserCommandFailed, "invalid download GUID"))?;
        let filename = begin.suggested_filename.clone();
        let name = Path::new(&filename)
            .file_name()
            .filter(|name| *name == filename.as_str())
            .ok_or_else(|| {
                driver_error(ErrorCode::BrowserCommandFailed, "invalid download filename")
            })?;
        // With AllowAndName, even Chrome versions that omit filePath can identify
        // the exact file by GUID. On shared Chrome, filePath may name another
        // session's directory if it configured the browser between commands.
        let source = completed
            .file_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.download_dir.join(&begin.guid));
        if source
            .file_name()
            .is_none_or(|name| name != begin.guid.as_str())
        {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "completed download path does not match its GUID",
            ));
        }
        let directory = self.download_dir.join(format!("download-{}", begin.guid));
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        let path = directory.join(name);
        tokio::fs::rename(source, &path)
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| driver_error(ErrorCode::BrowserCommandFailed, error))?;
        Ok(vec![
            Evidence::Download {
                filename,
                path: path.to_string_lossy().into_owned(),
                bytes: bytes.len() as u64,
                sha256: hex::encode(Sha256::digest(&bytes)),
                saved_to: path
                    .strip_prefix(&self.download_dir)
                    .ok()
                    .map(|relative| relative.to_string_lossy().into_owned()),
            },
            resolved.evidence,
        ])
    }
}

pub(super) fn ensure_automatic_download_modifier_support(
    modifiers: &[types::ClickModifier],
) -> Result<(), CommandError> {
    if modifiers.is_empty() {
        return Ok(());
    }
    Err(CommandError {
        code: ErrorCode::InvalidRequest,
        message: "click modifiers are not supported by automatic download capture".into(),
        layer: ErrorLayer::Driver,
        retryable: false,
    })
}
