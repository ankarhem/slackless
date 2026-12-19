//! Preferences > Audio & video section view.

use super::*;

impl Preferences {
    fn device_choice_button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
    ) -> Button {
        let btn = self.btn(Button::new(id).label(label));
        if selected {
            btn.primary().icon(IconName::Check)
        } else {
            btn.outline()
        }
    }

    pub(super) fn audio_video(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let (border, muted, success, card_bg) = (
            theme.border,
            theme.muted_foreground,
            theme.success,
            theme.secondary.opacity(0.35),
        );
        let active_in = self.settings.huddle_input_device.clone();
        let active_out = self.settings.huddle_output_device.clone();
        let meter_pct = (self.mic_level * 3.5).clamp(0.0, 1.0);
        let mic_active = self.mic_probe.is_some();

        let mic_picker = v_flex()
            .gap_2p5()
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .child(
                        self.device_choice_button(
                            "prefs-mic-default",
                            "System default",
                            active_in.is_none(),
                        )
                        .debug_selector(|| "prefs-mic-default".to_owned())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.settings.huddle_input_device = None;
                            this.refresh_audio_devices_and_probe(cx);
                            this.changed(cx);
                        })),
                    )
                    .children(
                        self.audio_devices
                            .inputs
                            .iter()
                            .enumerate()
                            .map(|(ix, dev)| {
                                let selected = active_in.as_deref() == Some(dev.name.as_str());
                                let name = dev.name.clone();
                                self.device_choice_button(
                                    ("prefs-mic", ix),
                                    dev.name.clone(),
                                    selected,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.settings.huddle_input_device = Some(name.clone());
                                        this.refresh_audio_devices_and_probe(cx);
                                        this.changed(cx);
                                    },
                                ))
                            }),
                    ),
            )
            .when(
                self.audio_loading && self.audio_devices.inputs.is_empty(),
                |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Detecting audio devices…"),
                    )
                },
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(card_bg)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(div().size(px(7.)).rounded_full().bg(if mic_active {
                                success
                            } else {
                                muted
                            }))
                            .child(div().text_xs().text_color(muted).child("Input level")),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(6.))
                            .rounded_full()
                            .bg(border.opacity(0.6))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::gpui::relative(meter_pct))
                                    .rounded_full()
                                    .bg(success),
                            ),
                    ),
            );

        let speaker_picker =
            v_flex()
                .gap_2p5()
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_1p5()
                        .child(
                            self.device_choice_button(
                                "prefs-spk-default",
                                "System default",
                                active_out.is_none(),
                            )
                            .debug_selector(|| "prefs-spk-default".to_owned())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings.huddle_output_device = None;
                                this.changed(cx);
                            })),
                        )
                        .children(self.audio_devices.outputs.iter().enumerate().map(
                            |(ix, dev)| {
                                let selected = active_out.as_deref() == Some(dev.name.as_str());
                                let name = dev.name.clone();
                                self.device_choice_button(
                                    ("prefs-spk", ix),
                                    dev.name.clone(),
                                    selected,
                                )
                                .debug_selector(|| format!("prefs-spk-{ix}"))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.settings.huddle_output_device = Some(name.clone());
                                        this.changed(cx);
                                    },
                                ))
                            },
                        )),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            self.btn(
                                Button::new("prefs-test-speaker")
                                    .outline()
                                    .icon(IconName::Play)
                                    .label("Test speaker"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.emit(PreferencesEvent::TestSpeaker(
                                    this.settings.huddle_output_device.clone(),
                                ));
                            })),
                        )
                        .child(
                            self.btn(
                                Button::new("prefs-refresh-audio")
                                    .ghost()
                                    .icon(IconName::RefreshCw)
                                    .label("Refresh devices"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_audio_devices_and_probe(cx);
                                cx.notify();
                            })),
                        ),
                );

        let dsp = v_flex()
            .gap_1p5()
            .child(self.checkbox(
                "prefs-huddle-aec",
                "Echo cancellation (WebRTC AEC3)",
                |s| &mut s.huddle_aec,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-ns",
                "Background noise suppression",
                |s| &mut s.huddle_ns,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-agc",
                "Automatic microphone gain control",
                |s| &mut s.huddle_agc,
                cx,
            ));

        let behavior = v_flex()
            .gap_1p5()
            .child(self.checkbox(
                "prefs-huddle-join-muted",
                "Mute my microphone when joining a huddle",
                |s| &mut s.huddle_join_muted,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-leave-lock",
                "Automatically leave a huddle when my computer locks",
                |s| &mut s.huddle_leave_on_lock,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-auto-popout",
                "Automatically open the Huddle window when joining",
                |s| &mut s.huddle_auto_open_window,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-sounds",
                "Play join, leave, and incoming huddle ring chimes",
                |s| &mut s.huddle_sounds,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-reactions",
                "Show floating emoji reaction animations in huddles",
                |s| &mut s.huddle_reaction_animations,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-captions",
                "Automatically enable live captions when joining",
                |s| &mut s.huddle_auto_captions,
                cx,
            ))
            .child(self.checkbox(
                "prefs-huddle-music",
                "Play ambient music while waiting alone in a huddle",
                |s| &mut s.huddle_music_when_alone,
                cx,
            ));

        let camera_group = self.audio_video_camera(cx);
        let transcripts_group = self.audio_video_transcripts(cx);

        v_flex()
            .child(transcripts_group)
            .child(camera_group)
            .child(self.group(
                "Microphone",
                Some("Choose which microphone Slackless uses for native huddles."),
                mic_picker,
                cx,
            ))
            .child(self.group(
                "Speaker",
                Some("Choose where huddle audio plays."),
                speaker_picker,
                cx,
            ))
            .child(self.group(
                "Audio processing",
                Some("Pure-Rust real-time DSP applied to captured microphone audio."),
                dsp,
                cx,
            ))
            .child(self.group("When joining a huddle", None, behavior, cx))
    }

    fn audio_video_transcripts(&mut self, cx: &mut Context<Self>) -> Div {
        let provider = self.settings.transcription_provider();
        let setup_opt = self
            .stt_setup_snapshot
            .as_ref()
            .filter(|s| s.provider == provider)
            .cloned();
        let downloading = self.stt_downloading == Some(provider);
        let deleting = self.stt_deleting;
        let provider_select = self.select(
            "prefs-huddle-stt-provider",
            &TRANSCRIPTION_PROVIDERS,
            |s| &mut s.huddle_transcription_provider,
            cx,
        );
        let save_toggle = self.checkbox(
            "prefs-huddle-save-transcripts",
            "Save huddle captions to local searchable SQLite archive (text-only, ~30 KB/hr)",
            |s| &mut s.huddle_save_transcripts,
            cx,
        );
        let (link_color, success_color, warn_color, muted_color) = {
            let theme = cx.theme();
            (
                theme.link,
                theme.success,
                theme.warning,
                theme.muted_foreground,
            )
        };

        let status_card = if provider.is_local() {
            // Parakeet's only binary is the ONNX Runtime library; Whisper needs whisper-cpp.
            let is_parakeet = provider == slackless_core::huddle::TranscriptionProvider::ParakeetV3;
            let (dot_color, title, badge, note, actions) = if let Some(setup) = setup_opt {
                let dot_color = if downloading || deleting {
                    link_color
                } else if setup.is_ready() {
                    success_color
                } else {
                    warn_color
                };
                let (title, badge, note): (String, Option<&'static str>, String) = if downloading {
                    (
                        format!("Downloading {}…", provider.label()),
                        Some("Downloading"),
                        self.stt_download_status.clone().unwrap_or_else(|| {
                            "Fetching model weights from Hugging Face…".to_owned()
                        }),
                    )
                } else if deleting {
                    (
                        format!("Removing {}…", provider.label()),
                        Some("Removing"),
                        self.stt_download_status
                            .clone()
                            .unwrap_or_else(|| "Removing local model files…".to_owned()),
                    )
                } else if setup.is_ready() {
                    (
                        provider.label().to_owned(),
                        None,
                        format!(
                            "{} on disk · loads into RAM only during active huddles (0 MB idle).",
                            format_bytes(setup.disk_bytes)
                        ),
                    )
                } else if !setup.model_ready {
                    let extra = if !setup.binary_ready && !is_parakeet {
                        " Also install brew install whisper-cpp for local Whisper."
                    } else {
                        " Runs natively in-process (no external tools required)."
                    };
                    (
                        format!("Model not downloaded ({})", setup.download_size_hint),
                        Some("Opt-in"),
                        self.stt_download_status.clone().unwrap_or_else(|| {
                            format!(
                                "0 MB on disk until you click Download.{extra} Stored in {}.",
                                setup.model_path.display()
                            )
                        }),
                    )
                } else if is_parakeet {
                    (
                        "ONNX Runtime missing".to_owned(),
                        Some("Runtime missing"),
                        self.stt_onnx_err.clone().unwrap_or_default(),
                    )
                } else {
                    (
                        "Whisper runtime missing".to_owned(),
                        Some("Install whisper-cpp"),
                        "Model weights found, but whisper-server / whisper-cli was not detected. Run: brew install whisper-cpp".to_owned(),
                    )
                };

                let actions = h_flex()
                    .items_center()
                    .gap_1p5()
                    .when(!setup.model_ready, |row| {
                        row.child(
                            self.btn(
                                Button::new("prefs-stt-download")
                                    .debug_selector(|| "prefs-stt-download".to_owned())
                                    .primary()
                                    .icon(IconName::Download)
                                    .disabled(self.stt_downloading.is_some() || deleting)
                                    .label(if downloading {
                                        "Downloading…".to_owned()
                                    } else {
                                        format!("Download ({})", setup.download_size_hint)
                                    }),
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.start_stt_model_download(provider, cx);
                                },
                            )),
                        )
                    })
                    .when(setup.model_ready && !downloading, |row| {
                        row.child(
                            self.btn(
                                Button::new("prefs-stt-delete")
                                    .debug_selector(|| "prefs-stt-delete".to_owned())
                                    .ghost()
                                    .icon(IconName::Trash)
                                    .disabled(deleting)
                                    .label(if deleting {
                                        "Removing…"
                                    } else {
                                        "Remove model"
                                    }),
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.start_stt_model_delete(provider, cx);
                                },
                            )),
                        )
                    });
                (dot_color, title, badge, note, actions)
            } else {
                let (dot_color, title, badge, note) = if downloading {
                    (
                        link_color,
                        format!("Downloading {}…", provider.label()),
                        Some("Downloading"),
                        self.stt_download_status.clone().unwrap_or_else(|| {
                            "Fetching model weights from Hugging Face…".to_owned()
                        }),
                    )
                } else {
                    (
                        muted_color,
                        format!("Checking {}…", provider.label()),
                        Some("Checking"),
                        self.stt_download_status.clone().unwrap_or_else(|| {
                            "Inspecting local model and runtime availability…".to_owned()
                        }),
                    )
                };
                (dot_color, title, badge, note, h_flex())
            };

            Some(
                self.status_card(
                    super::StatusCard {
                        dot_color,
                        title: title.into(),
                        chip: badge.map(SharedString::from),
                        detail: note.into(),
                        detail_is_err: false,
                        actions,
                    },
                    cx,
                )
                .debug_selector(|| "prefs-stt-status-card".to_owned()),
            )
        } else {
            None
        };

        self.group(
            "Searchable transcripts",
            Some("Choose Slack's built-in captions (0 MB on disk) or a local multilingual model loaded only during active huddles. Zero audio or video is ever saved."),
            v_flex()
                .gap_2p5()
                .child(self.labeled("Transcription provider", provider_select))
                .children(status_card)
                .child(save_toggle),
            cx,
        )
    }

    fn start_stt_model_download(
        &mut self,
        provider: slackless_core::huddle::TranscriptionProvider,
        cx: &mut Context<Self>,
    ) {
        use crate::preferences::download::{ModelProgress, ModelUpdate, spawn_model_download};
        if self.stt_downloading.is_some() || !provider.is_local() {
            return;
        }
        self.stt_downloading = Some(provider);
        self.stt_download_status = Some("Connecting to Hugging Face…".to_owned());
        cx.notify();

        let started = spawn_model_download(
            "slackless-stt-download",
            move |progress| {
                slackless_core::huddle::download_provider_model(provider, move |p| {
                    progress(ModelProgress {
                        file_name: p.file_name,
                        file_index: p.file_index,
                        file_count: p.file_count,
                        downloaded_bytes: p.downloaded_bytes,
                        total_bytes: p.total_bytes,
                    })
                })
            },
            cx,
            |prefs, update, cx| match update {
                ModelUpdate::Progress(line) => {
                    if prefs.stt_download_status.as_deref() != Some(line.as_str()) {
                        prefs.stt_download_status = Some(line);
                    }
                }
                ModelUpdate::Done(res) => {
                    prefs.stt_downloading = None;
                    prefs.stt_download_status = match res {
                        Ok(_) => None,
                        Err(err) => Some(format!("Download failed: {err}")),
                    };
                    prefs.refresh_stt_setup_snapshot(cx);
                }
            },
        );
        if let Err(err) = started {
            self.stt_downloading = None;
            self.stt_download_status = Some(format!("Failed to start download thread: {err}"));
            cx.notify();
        }
    }

    fn start_stt_model_delete(
        &mut self,
        provider: slackless_core::huddle::TranscriptionProvider,
        cx: &mut Context<Self>,
    ) {
        if self.stt_deleting || self.stt_downloading.is_some() || !provider.is_local() {
            return;
        }
        self.stt_deleting = true;
        self.stt_download_status = Some("Removing local model…".to_owned());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { slackless_core::huddle::delete_provider_model(provider) })
                .await;
            let _ = this.update(cx, |prefs, cx| {
                prefs.stt_deleting = false;
                match outcome {
                    Ok(freed) => {
                        prefs.stt_download_status = Some(format!(
                            "Removed local model (reclaimed {}).",
                            format_bytes(freed)
                        ));
                    }
                    Err(err) => {
                        prefs.stt_download_status = Some(format!("Could not remove model: {err}"));
                    }
                }
                prefs.refresh_stt_setup_snapshot(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn audio_video_camera(&mut self, cx: &mut Context<Self>) -> Div {
        use gpui_kit::gpui::{ObjectFit, StyledImage as _, img};

        let theme = cx.theme();
        let (border, muted, card_bg) = (theme.border, theme.muted_foreground, theme.muted);
        let active_cam = self.settings.huddle_camera_device;
        let preview_on = self.camera_preview_on;
        let preview_starting = self.camera_preview_starting;

        let picker = v_flex()
            .gap_2()
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .child(
                        self.device_choice_button(
                            "prefs-cam-default",
                            "System default",
                            active_cam.is_none(),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.settings.huddle_camera_device.is_some() {
                                this.settings.huddle_camera_device = None;
                                if this.camera_preview_on {
                                    this.restart_camera_preview(cx);
                                }
                                this.changed(cx);
                            }
                        })),
                    )
                    .children(self.cameras.iter().enumerate().map(|(ix, cam)| {
                        let selected = active_cam == Some(cam.index);
                        let cam_idx = cam.index;
                        self.device_choice_button(("prefs-cam", ix), cam.name.clone(), selected)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.settings.huddle_camera_device != Some(cam_idx) {
                                    this.settings.huddle_camera_device = Some(cam_idx);
                                    if this.camera_preview_on {
                                        this.restart_camera_preview(cx);
                                    }
                                    this.changed(cx);
                                }
                            }))
                    })),
            )
            .child(self.checkbox(
                "prefs-huddle-blur",
                "Blur my background by default when turning on camera",
                |s| &mut s.huddle_blur_background,
                cx,
            ))
            .child(
                h_flex().gap_2().child(
                    self.btn(
                        Button::new("prefs-cam-preview-toggle")
                            .outline()
                            .disabled(preview_starting)
                            .icon(if preview_on {
                                IconName::VideoOff
                            } else {
                                IconName::Video
                            })
                            .label(if preview_starting {
                                "Starting camera…"
                            } else if preview_on {
                                "Stop camera preview"
                            } else {
                                "Preview camera"
                            }),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.camera_preview_starting {
                            return;
                        }
                        if this.camera_preview_on {
                            this.stop_camera_preview(cx);
                            cx.notify();
                        } else {
                            this.start_camera_preview(cx);
                        }
                    })),
                ),
            )
            .when(preview_on, |el| {
                let preview = div()
                    .w(px(280.))
                    .h(px(158.))
                    .rounded_lg()
                    .overflow_hidden()
                    .bg(card_bg)
                    .border_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .justify_center();
                el.child(if let Some(frame) = self.camera_frame.clone() {
                    preview.child(img(frame).w_full().h_full().object_fit(ObjectFit::Cover))
                } else {
                    preview.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Starting camera preview…"),
                    )
                })
            });

        self.group(
            "Camera",
            Some("Choose your webcam and optional portrait background blur for native huddles."),
            picker,
            cx,
        )
    }
}
