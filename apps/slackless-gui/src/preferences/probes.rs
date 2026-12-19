//! Background audio-level and camera preview probe lifecycle for Preferences -> Audio & video.

use gpui_kit::gpui::Context;

use super::{Preferences, Section};

impl Preferences {
    /// Called when the Preferences window is re-opened on its remembered section: resumes the
    /// background audio probe only if currently viewing Audio & video.
    pub fn on_reopen(&mut self, cx: &mut Context<Self>) {
        if self.section == Section::AudioVideo {
            if self.mic_probe.is_none() && !self.audio_loading {
                self.refresh_audio_devices_and_probe(cx);
            }
            self.refresh_stt_setup_snapshot(cx);
        }
        if matches!(self.section, Section::Advanced | Section::Notifications) {
            self.refresh_semantic_snapshot(cx);
        }
        if self.section == Section::Advanced {
            self.refresh_ai_api_key_status(cx);
        }
    }

    /// Probe local STT model and runtime availability off the UI thread, guarded by a monotonic
    /// generation token so rapid provider switches never apply stale results.
    pub(super) fn refresh_stt_setup_snapshot(&mut self, cx: &mut Context<Self>) {
        let provider = self.settings.transcription_provider();
        self.stt_setup_gen = self.stt_setup_gen.wrapping_add(1);
        let generation = self.stt_setup_gen;
        self.stt_probed_provider = Some(provider);
        if !provider.is_local() {
            self.stt_setup_snapshot = None;
            self.stt_onnx_err = None;
            return;
        }
        if self
            .stt_setup_snapshot
            .as_ref()
            .is_some_and(|snap| snap.provider != provider)
        {
            self.stt_setup_snapshot = None;
            self.stt_onnx_err = None;
        }
        cx.spawn(async move |this, cx| {
            let (setup, onnx_err) = cx
                .background_executor()
                .spawn(async move {
                    let setup = slackless_core::huddle::detect_provider_setup(provider);
                    let onnx_err = if provider
                        == slackless_core::huddle::TranscriptionProvider::ParakeetV3
                        && setup.model_ready
                        && !setup.binary_ready
                    {
                        slackless_core::huddle::onnx_runtime::locate().err()
                    } else {
                        None
                    };
                    (setup, onnx_err)
                })
                .await;
            let _ = this.update(cx, |prefs, cx| {
                if prefs.stt_setup_gen != generation {
                    return;
                }
                prefs.stt_setup_snapshot = Some(setup);
                prefs.stt_onnx_err = onnx_err;
                cx.notify();
            });
        })
        .detach();
    }

    /// Release the live microphone & camera preview probes off the UI thread (called when leaving
    /// Audio & video or closing Preferences so hardware teardown never stalls the main thread).
    pub fn stop_mic_probe(&mut self, cx: &mut Context<Self>) {
        self.audio_probe_gen = self.audio_probe_gen.wrapping_add(1);
        self.audio_loading = false;
        if let Some(old) = self.mic_probe.take() {
            std::thread::spawn(move || drop(old));
        }
        self.mic_level = 0.0;
        self.stop_camera_preview(cx);
    }

    pub(super) fn stop_camera_preview(&mut self, cx: &mut Context<Self>) {
        self.camera_probe_gen = self.camera_probe_gen.wrapping_add(1);
        self.camera_probe_latest_gen
            .store(self.camera_probe_gen, std::sync::atomic::Ordering::SeqCst);
        self.camera_preview_on = false;
        self.camera_preview_starting = false;
        if let Some(old) = self.camera_probe.take() {
            let lock = self.camera_probe_lock.clone();
            std::thread::spawn(move || {
                let _guard = lock.lock();
                drop(old);
            });
        }
        if let Some(old) = self.camera_frame.take() {
            cx.drop_image(old, None);
        }
    }

    /// Start the live camera preview unless a preview is already starting or active.
    pub(super) fn start_camera_preview(&mut self, cx: &mut Context<Self>) {
        if self.camera_preview_on || self.camera_preview_starting || self.camera_probe.is_some() {
            return;
        }
        self.launch_camera_preview(cx);
    }

    /// Switch camera device while preview is active, dropping any old probe before opening the
    /// newly selected device so hardware handles never overlap.
    pub(super) fn restart_camera_preview(&mut self, cx: &mut Context<Self>) {
        self.launch_camera_preview(cx);
    }

    fn launch_camera_preview(&mut self, cx: &mut Context<Self>) {
        let old_probe = self.camera_probe.take();
        if let Some(old_frame) = self.camera_frame.take() {
            cx.drop_image(old_frame, None);
        }
        self.camera_probe_gen = self.camera_probe_gen.wrapping_add(1);
        let probe_gen = self.camera_probe_gen;
        self.camera_probe_latest_gen
            .store(probe_gen, std::sync::atomic::Ordering::SeqCst);
        self.camera_preview_on = true;
        self.camera_preview_starting = true;
        cx.notify();

        #[cfg(test)]
        {
            if let Some(old) = old_probe {
                let lock = self.camera_probe_lock.clone();
                std::thread::spawn(move || {
                    let _guard = lock.lock();
                    drop(old);
                });
            }
            self.camera_preview_starting = false;
        }
        #[cfg(not(test))]
        {
            let device_index = self.settings.huddle_camera_device;
            let blur = self.settings.huddle_blur_background;
            let lock = self.camera_probe_lock.clone();
            let latest_gen = self.camera_probe_latest_gen.clone();
            cx.spawn(async move |this, cx| {
                let start_lock = lock.clone();
                let start_latest_gen = latest_gen.clone();
                let probe = cx
                    .background_executor()
                    .spawn(async move {
                        let _guard = start_lock.lock();
                        drop(old_probe);
                        if start_latest_gen.load(std::sync::atomic::Ordering::SeqCst) != probe_gen {
                            return None;
                        }
                        let probe =
                            slackless_core::huddle::CameraPreviewProbe::start(device_index, blur)
                                .ok();
                        if start_latest_gen.load(std::sync::atomic::Ordering::SeqCst) != probe_gen {
                            drop(probe);
                            return None;
                        }
                        probe
                    })
                    .await;

                let started = this
                    .update(cx, |prefs, cx| {
                        if prefs.camera_probe_gen != probe_gen
                            || prefs.section != Section::AudioVideo
                        {
                            if prefs.camera_probe_gen == probe_gen {
                                prefs.camera_preview_starting = false;
                                prefs.camera_preview_on = false;
                                cx.notify();
                            }
                            if let Some(stale) = probe {
                                let drop_lock = lock.clone();
                                std::thread::spawn(move || {
                                    let _guard = drop_lock.lock();
                                    drop(stale);
                                });
                            }
                            return false;
                        }
                        prefs.camera_preview_starting = false;
                        prefs.camera_probe = probe;
                        if prefs.camera_probe.is_none() {
                            prefs.camera_preview_on = false;
                        }
                        cx.notify();
                        prefs.camera_probe.is_some()
                    })
                    .unwrap_or(false);

                if !started {
                    return;
                }
                // Each frame the probe goes to the background executor and comes back: fitting
                // the frame to the preview and copying it into an image both cost a whole frame,
                // which the UI thread must not pay twelve times a second.
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(80))
                        .await;
                    let Some((probe, blur)) = this
                        .update(cx, |prefs, _| {
                            if prefs.camera_probe_gen != probe_gen {
                                return None;
                            }
                            let blur = prefs.settings.huddle_blur_background;
                            prefs.camera_probe.take().map(|probe| (probe, blur))
                        })
                        .ok()
                        .flatten()
                    else {
                        break;
                    };
                    let frame_lock = lock.clone();
                    let frame_latest_gen = latest_gen.clone();
                    let (mut probe, image) = cx
                        .background_executor()
                        .spawn(async move {
                            let _guard = frame_lock.lock();
                            if frame_latest_gen.load(std::sync::atomic::Ordering::SeqCst)
                                != probe_gen
                            {
                                drop(probe);
                                return (None, None);
                            }
                            probe.set_blur(blur);
                            let image = probe
                                .latest_frame()
                                .and_then(crate::huddle_video::frame_into_render_image);
                            if frame_latest_gen.load(std::sync::atomic::Ordering::SeqCst)
                                != probe_gen
                            {
                                drop(probe);
                                return (None, None);
                            }
                            (Some(probe), image)
                        })
                        .await;
                    let keep = this
                        .update(cx, |prefs, cx| {
                            if prefs.camera_probe_gen != probe_gen {
                                return false;
                            }
                            prefs.camera_probe = probe.take();
                            if let Some(img) = image {
                                if let Some(old) = prefs.camera_frame.replace(img) {
                                    cx.drop_image(old, None);
                                }
                                cx.notify();
                            }
                            prefs.camera_probe.is_some()
                        })
                        .unwrap_or(false);
                    // Stopped meanwhile: release the camera off the UI thread, as stopping does.
                    if let Some(stale) = probe {
                        let drop_lock = lock.clone();
                        std::thread::spawn(move || {
                            let _guard = drop_lock.lock();
                            drop(stale);
                        });
                    }
                    if !keep {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    pub(super) fn refresh_audio_devices_and_probe(&mut self, cx: &mut Context<Self>) {
        self.audio_probe_gen = self.audio_probe_gen.wrapping_add(1);
        if let Some(old) = self.mic_probe.take() {
            std::thread::spawn(move || drop(old));
        }
        #[cfg(test)]
        {
            self.audio_loading = false;
            cx.notify();
        }
        #[cfg(not(test))]
        {
            let probe_gen = self.audio_probe_gen;
            self.audio_loading = true;
            let wanted = self.settings.huddle_input_device.clone();
            cx.spawn(async move |this, cx| {
                let (devices, cameras, probe) = cx
                    .background_executor()
                    .spawn(async move {
                        let devices = slackless_core::huddle::list_audio_devices();
                        let cameras = slackless_core::huddle::list_cameras();
                        let probe =
                            slackless_core::huddle::MicLevelProbe::start(wanted.as_deref()).ok();
                        (devices, cameras, probe)
                    })
                    .await;

                let started = this
                    .update(cx, |prefs, cx| {
                        if prefs.audio_probe_gen != probe_gen
                            || prefs.section != Section::AudioVideo
                        {
                            if let Some(stale) = probe {
                                std::thread::spawn(move || drop(stale));
                            }
                            return false;
                        }
                        prefs.audio_devices = devices;
                        prefs.cameras = cameras;
                        prefs.audio_loading = false;
                        prefs.mic_probe = probe;
                        cx.notify();
                        prefs.mic_probe.is_some()
                    })
                    .unwrap_or(false);

                if !started {
                    return;
                }
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(80))
                        .await;
                    let keep = this
                        .update(cx, |prefs, cx| {
                            if prefs.audio_probe_gen != probe_gen {
                                return false;
                            }
                            if let Some(probe) = &prefs.mic_probe {
                                prefs.mic_level = probe.level();
                                cx.notify();
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);
                    if !keep {
                        break;
                    }
                }
            })
            .detach();
        }
    }
}
