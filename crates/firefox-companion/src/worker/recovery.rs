//! Firefox form-control recovery and credential fill.
use super::*;
use worker_pool::control_action_fill::ControlActionAdapter;

impl FirefoxCompanionWorker {
    pub(super) async fn recover_control(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
        _activated: bool,
    ) -> Result<Option<(FirefoxPreparedControl, FormControl)>, CommandError> {
        match self.resolve(page_id, target, require_visible).await {
            Ok(prepared) => Ok(self
                .describe(&prepared, target)
                .await
                .ok()
                .flatten()
                .map(|control| (prepared, control))),
            Err(_) => Ok(None),
        }
    }

    pub(super) async fn fill_control_credential(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        name: &str,
    ) -> Result<(), CommandError> {
        let origin = self.context_origin(&prepared.context).await?;
        let credential = worker_pool::credentials::select(&self.credentials, name, &origin)?;
        let secret = worker_pool::credentials::resolve(credential).await?;
        if self.context_origin(&prepared.context).await? != origin {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "the field's page changed origin while its credential was read",
                false,
            ));
        }
        self.evaluate_control_script(page_id, &prepared.spec, &secret.fill_script())
            .await?;
        Ok(())
    }
}

#[async_trait]
impl worker_pool::control_action_fill::ControlActionAdapter for FirefoxCompanionWorker {
    type Prepared = FirefoxPreparedControl;

    fn detached(&self) -> CommandError {
        driver_error(
            ErrorCode::TargetDetached,
            "form control was replaced after dispatch",
            true,
        )
    }

    async fn read_control_structure(
        &self,
        page_id: &PageId,
    ) -> Result<Vec<types::RevealedControl>, CommandError> {
        let encoded = self
            .read_form_projection(page_id, worker_pool::form_structure_expression())
            .await?;
        worker_pool::decode_form_structure(&encoded)
    }

    async fn resolve(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        _require_visible: bool,
    ) -> Result<FirefoxPreparedControl, CommandError> {
        let spec = dom_engine::control_target_spec(target);
        let top_context = self.context(page_id).await?;
        let (context, selector) = self
            .resolve_input_target(page_id, &top_context, "", Some(&spec))
            .await?;
        Ok(FirefoxPreparedControl {
            context,
            selector,
            spec,
        })
    }

    async fn describe(
        &self,
        prepared: &FirefoxPreparedControl,
        target: &FormControlTarget,
    ) -> Result<Option<FormControl>, CommandError> {
        self.describe_control(&prepared.context, &prepared.selector, target)
            .await
    }

    async fn recover(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
        _activated: bool,
    ) -> Result<Option<(FirefoxPreparedControl, FormControl)>, CommandError> {
        self.recover_control(page_id, target, require_visible, _activated)
            .await
    }

    async fn leave(&self, prepared: &FirefoxPreparedControl) -> Result<bool, CommandError> {
        let selector = serde_json::to_string(&prepared.selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let script = worker_pool::typed_focus::LEAVE_FIELD_SCRIPT;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!("(()=>{{const el={COMPOSED_QUERY}({selector});if(!el)return false;{script}}})()"),
                    "target": {"context": prepared.context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        Ok(response
            .pointer("/result/value")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    async fn type_text(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        value: &str,
        clear_first: bool,
    ) -> Result<(), CommandError> {
        if value.contains(['\r', '\n']) {
            let control = self.combobox(page_id, prepared).await?;
            let multiline = worker_pool::combobox::ComboboxControl::eval_json(
                &control,
                worker_pool::control_action_fill::MULTILINE_CONTROL_SCRIPT,
            )
            .await?
            .as_bool()
                == Some(true);
            worker_pool::control_action_fill::reject_single_line_newline(value, multiline)?;
        }
        worker_pool::InputEngine::type_text(
            self,
            page_id,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(prepared.spec.clone()),
                value: value.to_owned(),
                clear_first,
                expected_url: None,
            },
        )
        .await?;
        Ok(())
    }

    async fn set_checked(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        checked: bool,
    ) -> Result<(), CommandError> {
        // Firefox checks a box by typing the bool. That is this adapter's
        // primitive, not a Chromium call.
        worker_pool::InputEngine::type_text(
            self,
            page_id,
            &TypeTextCommand {
                selector: String::new(),
                target: Some(prepared.spec.clone()),
                value: checked.to_string(),
                clear_first: false,
                expected_url: None,
            },
        )
        .await?;
        Ok(())
    }

    async fn native_options(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
    ) -> Result<Vec<types::FormOption>, CommandError> {
        let control = self.combobox(page_id, prepared).await?;
        let options = worker_pool::combobox::ComboboxControl::eval_json(
            &control,
            worker_pool::control_action_fill::NATIVE_SELECT_OPTIONS,
        )
        .await?;
        serde_json::from_value(options).map_err(|error| {
            driver_error(ErrorCode::BrowserCommandFailed, error.to_string(), false)
        })
    }

    async fn select_one(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        value: &str,
        kind: types::FormControlKind,
    ) -> Result<String, CommandError> {
        if worker_pool::presses_options(kind) {
            let control = self.combobox(page_id, prepared).await?;
            return worker_pool::combobox::select_option(&control, value).await;
        }
        self.select_option_committed(page_id, &prepared.spec, value)
            .await
    }

    async fn select_many(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        values: &[String],
        kind: types::FormControlKind,
    ) -> Result<Option<Vec<String>>, CommandError> {
        if kind == types::FormControlKind::Combobox {
            let control = self.combobox(page_id, prepared).await?;
            return worker_pool::combobox::select_options(&control, values)
                .await
                .map(Some);
        }
        self.evaluate_control_script(page_id, &prepared.spec, &format!("const requested=new Set({});if(!(el instanceof HTMLSelectElement)||!el.multiple)return false;const norm=s=>s.trim().toLowerCase();const wanted=new Map();for(const value of requested){{const byValue=[...el.options].filter(option=>option.value===value);const matches=byValue.length?byValue:[...el.options].filter(option=>norm(option.label)===norm(value)||norm(option.textContent)===norm(value));if(matches.length!==1||matches[0].disabled)return false;wanted.set(matches[0].value,true)}}for(const option of el.options)option.selected=wanted.has(option.value);", serde_json::to_string(values).map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?)).await?;
        Ok(None)
    }

    async fn set_files(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        _before: &FormControl,
        paths: &[String],
    ) -> Result<Evidence, CommandError> {
        worker_pool::InputEngine::upload_files(
            self,
            page_id,
            &UploadFilesCommand {
                selector: String::new(),
                target: Some(prepared.spec.clone()),
                paths: paths.to_vec(),
            },
        )
        .await?
        .into_iter()
        .find(|item| matches!(item, Evidence::Upload { .. }))
        .ok_or_else(|| {
            driver_error(
                ErrorCode::BrowserCommandFailed,
                "upload returned no file evidence",
                false,
            )
        })
    }

    async fn clear(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        kind: types::FormControlKind,
    ) -> Result<(), CommandError> {
        if kind == types::FormControlKind::ContentEditable {
            worker_pool::InputEngine::type_text(
                self,
                page_id,
                &TypeTextCommand {
                    selector: String::new(),
                    target: Some(prepared.spec.clone()),
                    value: String::new(),
                    clear_first: true,
                    expected_url: None,
                },
            )
            .await?;
            return Ok(());
        }
        self.evaluate_control_script(page_id, &prepared.spec, "if(el instanceof HTMLSelectElement)for(const option of el.options)option.selected=false;else if(el instanceof HTMLInputElement&&(el.type==='checkbox'||el.type==='radio'))el.checked=false;else if('value'in el)el.value='';else if(el.isContentEditable)el.textContent='';else return false;").await?;
        Ok(())
    }

    async fn activate(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
    ) -> Result<(), CommandError> {
        worker_pool::InputEngine::click(
            self,
            page_id,
            &ClickCommand {
                selector: prepared.selector.clone(),
                target: Some(prepared.spec.clone()),
                boundary: false,
                expected_url: None,
                modifiers: Vec::new(),
            },
        )
        .await?;
        Ok(())
    }

    async fn fill_credential(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        target: &FormControlTarget,
        name: &str,
    ) -> Result<(), CommandError> {
        self.fill_control_credential(page_id, prepared, target, name)
            .await
    }

    async fn take_peer_new_password(
        &self,
        prepared: &FirefoxPreparedControl,
    ) -> Result<bool, CommandError> {
        let selector = serde_json::to_string(&prepared.selector)
            .map_err(|error| driver_error(ErrorCode::InvalidRequest, error.to_string(), false))?;
        let response = self
            .transport
            .send(
                "script.evaluate",
                json!({
                    "expression": format!(
                        "(()=>{{const el={COMPOSED_QUERY}({selector});if(!el)return false;{}}})()",
                        worker_pool::control_action_fill::PEER_NEW_PASSWORD_SCRIPT
                    ),
                    "target": {"context": prepared.context, "sandbox": COMPANION_SANDBOX},
                    "awaitPromise": false,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        Ok(response.pointer("/result/value").and_then(Value::as_bool) == Some(true))
    }

    fn decorate(&self, mut evidence: Vec<Evidence>) -> Vec<Evidence> {
        evidence.push(self.evidence(InteractionPath::EngineNative));
        evidence
    }
}
