use super::*;

#[async_trait]
impl worker_pool::CaptureEngine for FirefoxCompanionWorker {
    async fn capture_screenshot(
        &self,
        page_id: &PageId,
        command: &CaptureScreenshotCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        let (origin, clip) = match &command.mode {
            ScreenshotMode::Viewport => ("viewport", None),
            ScreenshotMode::FullPage => ("document", None),
            ScreenshotMode::Clip {
                x,
                y,
                width,
                height,
            } => {
                if ![x, y, width, height]
                    .into_iter()
                    .all(|value| value.is_finite() && *value >= 0.0)
                    || *width == 0.0
                    || *height == 0.0
                {
                    return Err(driver_error(
                        ErrorCode::InvalidRequest,
                        "clip screenshot bounds must be finite and positive",
                        false,
                    ));
                }
                (
                    "viewport",
                    Some(json!({
                        "type": "box",
                        "x": x,
                        "y": y,
                        "width": width,
                        "height": height,
                    })),
                )
            }
            ScreenshotMode::Element { target } => (
                "document",
                Some(
                    self.element_screenshot_clip(page_id, &context, target)
                        .await?,
                ),
            ),
        };
        let session_id = self.session_id.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot artifact storage is not configured",
                false,
            )
        })?;
        let artifacts = self.artifacts.as_ref().ok_or_else(|| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot artifact storage is not configured",
                false,
            )
        })?;
        let captured_at = types::WireTimestamp::now();
        let url = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": "globalThis.location.href",
                    "target": {"context": context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await
            .ok()
            .and_then(|response| {
                response
                    .pointer("/result/value")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let mut params = json!({"context": context, "origin": origin});
        if let Some(clip) = clip {
            params["clip"] = clip;
        }
        let response = self
            .transport
            .send("browsingContext.captureScreenshot", params)
            .await?;
        let encoded = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::ScreenshotCaptureFailed,
                    "Firefox screenshot omitted PNG data",
                    false,
                )
            })?;
        if encoded.len() > MAX_SCREENSHOT_BYTES.saturating_mul(4) / 3 + 8 {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its encoded bound",
                false,
            ));
        }
        let bytes = BASE64.decode(encoded).map_err(|_| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot returned invalid base64",
                false,
            )
        })?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its byte bound",
                false,
            ));
        }
        let bytes = command
            .max_edge
            .and_then(|edge| artifact_store::image::shrink_png(&bytes, edge))
            .unwrap_or(bytes);
        let record = artifacts
            .put_png(session_id, page_id, &bytes)
            .await
            .map_err(|error| {
                driver_error(ErrorCode::ScreenshotCaptureFailed, error.to_string(), false)
            })?;
        Ok(vec![Evidence::Screenshot {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            width: record.width,
            height: record.height,
            bytes: record.bytes,
            sha256: record.sha256,
            origin: types::ScreenshotOrigin {
                session_id: Some(session_id.clone()),
                workflow_id: None,
                page_id: Some(page_id.clone()),
                url,
                captured_at: Some(captured_at),
            },
        }])
    }

    async fn print_to_pdf(
        &self,
        page_id: &PageId,
        command: &types::PrintToPdfCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        if let Some(scale) = command.scale {
            if !(0.1..=2.0).contains(&scale) {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "PDF scale must be within 0.1..=2.0",
                    false,
                ));
            }
        }
        let mut params = json!({
            "context": context,
            "landscape": command.landscape,
            "background": command.print_background,
        });
        if let Some(scale) = command.scale {
            params["scale"] = json!(scale);
        }
        if let Some(ranges) = &command.page_ranges {
            params["pageRanges"] = json!([ranges]);
        }
        let response = self.transport.send("browsingContext.print", params).await?;
        let encoded = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox PDF omitted document data",
                    false,
                )
            })?;
        if encoded.len() > MAX_SCREENSHOT_BYTES.saturating_mul(4) / 3 + 8 {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox PDF exceeded its encoded bound",
                false,
            ));
        }
        let bytes = BASE64.decode(encoded).map_err(|_| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox PDF returned invalid base64",
                false,
            )
        })?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox PDF exceeded its byte bound",
                false,
            ));
        }
        if bytes.len() < 5 || &bytes[..5] != b"%PDF-" {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                "Firefox print did not return PDF bytes",
                false,
            ));
        }
        let record = self
            .artifacts
            .as_ref()
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox PDF artifact storage is not configured",
                    false,
                )
            })?
            .put(
                self.session_id.as_ref().ok_or_else(page_missing)?,
                page_id,
                "application/pdf",
                "pdf",
                &bytes,
                MAX_SCREENSHOT_BYTES,
            )
            .await
            .map_err(|error| {
                driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
            })?;
        Ok(vec![Evidence::PdfArtifact {
            artifact_id: record.artifact_id,
            media_type: record.media_type,
            bytes: record.bytes,
            sha256: record.sha256,
        }])
    }

    async fn screenshot_bytes(&self, page_id: &PageId) -> Result<Vec<u8>, CommandError> {
        let context = self.context(page_id).await?;
        let response = self
            .transport
            .send(
                "browsingContext.captureScreenshot",
                json!({"context": context, "origin": "viewport"}),
            )
            .await?;
        let encoded = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::ScreenshotCaptureFailed,
                    "Firefox screenshot omitted PNG data",
                    false,
                )
            })?;
        if encoded.len() > MAX_SCREENSHOT_BYTES.saturating_mul(4) / 3 + 8 {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its encoded bound",
                false,
            ));
        }
        let bytes = BASE64.decode(encoded).map_err(|_| {
            driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot returned invalid base64",
                false,
            )
        })?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err(driver_error(
                ErrorCode::ScreenshotCaptureFailed,
                "Firefox screenshot exceeded its byte bound",
                false,
            ));
        }
        Ok(bytes)
    }
}

#[async_trait]
impl worker_pool::PageConfigurationEngine for FirefoxCompanionWorker {
    async fn emulate(
        &self,
        page_id: &PageId,
        command: &types::EmulateCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        if let Some(viewport) = command.viewport {
            if viewport.width == 0
                || viewport.height == 0
                || viewport.width > 16384
                || viewport.height > 16384
            {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "viewport dimensions must be within 1..=16384",
                    false,
                ));
            }
            self.transport
                .send(
                    "browsingContext.setViewport",
                    json!({
                        "context": context,
                        "viewport": {"width": viewport.width, "height": viewport.height},
                    }),
                )
                .await?;
        }
        if let Some(coordinates) = command.geolocation {
            if !coordinates.latitude.is_finite()
                || !coordinates.longitude.is_finite()
                || !(-90.0..=90.0).contains(&coordinates.latitude)
                || !(-180.0..=180.0).contains(&coordinates.longitude)
            {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "geolocation coordinates are out of range",
                    false,
                ));
            }
            let mut params = json!({
                "context": context,
                "coordinates": {
                    "latitude": coordinates.latitude,
                    "longitude": coordinates.longitude,
                },
            });
            if let Some(accuracy) = coordinates.accuracy {
                params["coordinates"]["accuracy"] = json!(accuracy);
            }
            self.transport
                .send("session.setGeolocationOverride", params)
                .await
                .map_err(|error| {
                    driver_error(
                        ErrorCode::BrowserCommandFailed,
                        format!(
                            "geolocation override is not supported by this browser: {}",
                            error.message
                        ),
                        false,
                    )
                })?;
        }
        Ok(vec![Evidence::Emulation {
            viewport: command.viewport,
            geolocation: command.geolocation,
        }])
    }

    async fn set_focus_emulation(
        &self,
        _page_id: &PageId,
        _command: &types::SetFocusEmulationCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let message = worker_pool::EngineFeatureSupport::for_engine(
            companion_protocol::BrowserEngine::Firefox,
        )
        .incompatibility(worker_pool::EngineFeature::FocusEmulation)
        .map(|item| item.reason)
        .unwrap_or("Firefox does not support focus emulation");
        Err(driver_error(
            ErrorCode::BrowserCommandFailed,
            message,
            false,
        ))
    }

    async fn set_emulated_media(
        &self,
        page_id: &PageId,
        command: &types::SetEmulatedMediaCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        if !command.media.is_empty() && command.media != "screen" {
            return Err(driver_error(
                ErrorCode::InvalidRequest,
                "Firefox media emulation supports screen media and prefers-color-scheme",
                false,
            ));
        }
        let mut features = serde_json::Map::new();
        for (name, value) in &command.features {
            if name != "prefers-color-scheme" {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    format!("Firefox cannot override the {name} media feature"),
                    false,
                ));
            }
            if value != "light" && value != "dark" {
                return Err(driver_error(
                    ErrorCode::InvalidRequest,
                    "prefers-color-scheme must be light or dark",
                    false,
                ));
            }
            features.insert(name.clone(), json!(value));
        }
        let context = self.context(page_id).await?;
        self.transport
            .send(
                "emulation.setMediaFeaturesOverride",
                json!({
                    "contexts": [context],
                    "features": if features.is_empty() {
                        Value::Null
                    } else {
                        Value::Object(features)
                    },
                }),
            )
            .await?;
        Ok(vec![Evidence::Configuration {
            name: "emulatedMedia".into(),
            value: serde_json::to_string(command).map_err(|error| {
                driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
            })?,
        }])
    }
}

#[async_trait]
impl worker_pool::JavaScriptEngine for FirefoxCompanionWorker {
    async fn evaluate_javascript(
        &self,
        page_id: &PageId,
        command: &EvaluateJavaScriptCommand,
    ) -> Result<Vec<Evidence>, CommandError> {
        let context = self.context(page_id).await?;
        let timeout_ms = command.timeout_ms.clamp(1, MAX_JS_TIMEOUT_MS);
        // Page realm (no companion sandbox) so fingerprint preload patches are visible.
        // JSON.stringify avoids BiDi RemoteValue object graphs for collector probes.
        let wrapped = format!(
            "(async () => {{\n  const __bobby_v = await ({expr});\n  return JSON.stringify(__bobby_v === undefined ? null : __bobby_v);\n}})()",
            expr = command.expression
        );
        let response = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            self.transport.send(
                "script.evaluate",
                json!({
                    "expression": wrapped,
                    "target": {"context": context},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            ),
        )
        .await
        .map_err(|_| {
            driver_error(
                ErrorCode::DeadlineExceeded,
                format!("Firefox JavaScript evaluation exceeded {timeout_ms} ms"),
                true,
            )
        })??;
        if let Some(exception) = response.get("exceptionDetails") {
            return Err(driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("Firefox JavaScript evaluation failed: {exception}"),
                false,
            ));
        }
        let raw = response
            .pointer("/result/value")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                driver_error(
                    ErrorCode::BrowserCommandFailed,
                    "Firefox JavaScript evaluation did not return a JSON string",
                    false,
                )
            })?;
        let truncated = raw.len() > MAX_JS_RESULT_BYTES;
        let slice = truncate_utf8(raw, MAX_JS_RESULT_BYTES);
        let value: Value = serde_json::from_str(slice).map_err(|error| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                format!("Firefox JavaScript result was not valid JSON: {error}"),
                false,
            )
        })?;
        Ok(vec![
            Evidence::JavaScriptResult { value, truncated },
            self.evidence(InteractionPath::EngineNative),
        ])
    }
}

impl worker_pool::WaitProvider for FirefoxCompanionWorker {
    fn observer<'a>(
        &'a self,
        page_id: &'a PageId,
    ) -> Box<dyn worker_pool::wait::WaitObserver + 'a> {
        Box::new(FirefoxWaitObserver {
            worker: self,
            page_id,
        })
    }
}
