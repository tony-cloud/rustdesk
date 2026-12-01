use super::{display, DisplayRules, LoginConfigHandler};
use base::{
    config::keys,
    message_proto::{
        supported_decoding::PreferCodec, Chroma, Message, Misc, OptionMessage, SupportedDecoding,
    },
};
use hbb_common::config::PeerDisplayOption::{self, *};

impl LoginConfigHandler {
    pub(super) fn has_managed_custom_video(&self) -> bool {
        [CustomImageQuality, CustomFps]
            .into_iter()
            .any(|option| self.peer_display.get(option).is_some())
    }

    pub(super) fn uses_managed_custom_video(&self, rules: &DisplayRules) -> bool {
        self.has_managed_custom_video()
            || rules.applies_to(CustomImageQuality)
            || rules.applies_to(CustomFps)
    }

    pub(super) fn apply_managed_custom_video(&self, message: &mut OptionMessage) {
        let quality = self
            .peer_display
            .get(CustomImageQuality)
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| {
                self.load_config()
                    .custom_image_quality
                    .first()
                    .copied()
                    .unwrap_or(50)
            });
        let fps = self
            .peer_display
            .get(CustomFps)
            .and_then(|value| CustomFps.video_number(value))
            .or_else(|| {
                self.options.get(keys::OPTION_CUSTOM_FPS).map(|value| {
                    CustomFps
                        .video_number(value)
                        .unwrap_or_else(|| value.parse().unwrap_or(30))
                })
            });
        message.custom_image_quality = self.wire_custom_quality(quality);
        if let Some(fps) = fps {
            let fps = self.wire_custom_fps(fps);
            message.custom_fps = fps;
            *self.custom_fps.lock().unwrap() = Some(fps as usize);
        }
    }

    fn wire_custom_quality(&self, quality: i32) -> i32 {
        let quality = if quality > 100 && self.public_relay_video_limits() {
            50
        } else {
            quality
        };
        quality << 8
    }

    fn wire_custom_fps(&self, fps: i32) -> i32 {
        if fps > 30 && self.public_relay_video_limits() {
            30
        } else {
            fps
        }
    }

    fn public_relay_video_limits(&self) -> bool {
        crate::using_public_server() && self.direct != Some(true)
    }

    pub(super) fn edit_custom_quality(
        &mut self,
        rules: &DisplayRules,
        quality: i32,
    ) -> Option<Message> {
        if self.peer_display_edit_locked(CustomImageQuality, rules)
            || !(10..=2000).contains(&quality)
        {
            return None;
        }
        let selects_custom = self.get_image_quality() != "custom";
        let mut config = self.load_config();
        let changed = if selects_custom {
            config.image_quality = "custom".to_owned();
            &[ImageQuality, CustomImageQuality][..]
        } else {
            &[CustomImageQuality][..]
        };
        config.custom_image_quality = vec![quality];
        if !self.save_display_config_changes(config, rules, changed) {
            return None;
        }
        self.peer_display
            .edit(CustomImageQuality, quality.to_string());
        let mut option = OptionMessage::default();
        if selects_custom && self.uses_managed_custom_video(rules) {
            self.apply_managed_custom_video(&mut option);
        } else {
            option.custom_image_quality = self.wire_custom_quality(quality);
        }
        Some(video_option_message(option))
    }

    pub(crate) fn save_custom_fps(&mut self, fps: i32) -> Option<Message> {
        self.save_custom_fps_with_rules(&DisplayRules::current(), fps)
    }

    fn save_custom_fps_with_rules(&mut self, rules: &DisplayRules, fps: i32) -> Option<Message> {
        if self.peer_display_edit_locked(ImageQuality, rules)
            || self.peer_display_edit_locked(CustomFps, rules)
        {
            return None;
        }
        let managed = self.uses_managed_custom_video(rules);
        if !managed && !rules.preserves_peer_preferences() {
            return Some(self.set_custom_fps(fps, true));
        }
        if !(5..=120).contains(&fps) {
            return None;
        }
        let mut config = self.load_config();
        config
            .options
            .insert(keys::OPTION_CUSTOM_FPS.to_owned(), fps.to_string());
        if !self.save_display_config(config, rules, Some(CustomFps)) {
            return None;
        }
        self.peer_display.edit(CustomFps, fps.to_string());
        if managed {
            if self.get_image_quality() != "custom" {
                return None;
            }
            return Some(self.set_custom_fps(self.wire_custom_fps(fps), false));
        }
        Some(self.set_custom_fps(fps, false))
    }

    pub(super) fn save_nested_video_option(
        &mut self,
        option: PeerDisplayOption,
        value: &str,
        rules: &DisplayRules,
    ) -> Option<bool> {
        if !matches!(option, CustomFps | CodecPreference | I444)
            || (!rules.preserves_peer_preferences() && self.peer_display.get(option).is_none())
        {
            return None;
        }
        if self.peer_display_edit_locked(option, rules)
            || (option == CustomFps && self.peer_display_edit_locked(ImageQuality, rules))
            || !display::valid_peer_value(option, value)
        {
            return Some(false);
        }
        let mut config = self.load_config();
        let stored = if option == I444 && value == "N" {
            ""
        } else {
            value
        };
        config
            .options
            .insert(option.key().to_owned(), stored.to_owned());
        if !self.save_display_config(config, rules, Some(option)) {
            return Some(false);
        }
        let effective = if option == I444 && stored.is_empty() {
            "N"
        } else {
            stored
        };
        self.peer_display.edit(option, effective.to_owned());
        Some(true)
    }

    #[cfg(feature = "flutter")]
    pub(crate) fn set_session_codec_preference(&mut self, value: String) -> Option<Message> {
        match self.save_nested_video_option(CodecPreference, &value, &DisplayRules::current()) {
            Some(false) => return None,
            Some(true) => {}
            None => self.set_option(CodecPreference.key().to_owned(), value),
        }
        Some(self.update_supported_decodings())
    }

    pub(super) fn apply_managed_decode_preferences(&self, decoding: &mut SupportedDecoding) {
        if let Some(codec) = self.peer_display.get(CodecPreference) {
            decoding.prefer = match codec {
                "vp8" => PreferCodec::VP8,
                "vp9" => PreferCodec::VP9,
                "av1" => PreferCodec::AV1,
                "h264" => PreferCodec::H264,
                "h265" => PreferCodec::H265,
                _ => PreferCodec::Auto,
            }
            .into();
        }
        if let Some(chroma) = self.peer_display.get(I444) {
            decoding.prefer_chroma = if chroma == "Y" {
                Chroma::I444
            } else {
                Chroma::I420
            }
            .into();
        }
    }
}

pub(super) fn video_option_message(option: OptionMessage) -> Message {
    let mut misc = Misc::new();
    misc.set_option(option);
    let mut message = Message::new();
    message.set_misc(misc);
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{use_texture_render, CodecFormat, ConnType, Decoder, ImageQuality};
    use hbb_common::config::{Config, PeerConfig};
    use serde_json::{json, Value};
    use std::{fs, path::PathBuf};
    use uuid::Uuid;

    struct PeerFile(PathBuf);

    impl PeerFile {
        fn start(contents: &str) -> (LoginConfigHandler, Self) {
            let id = format!("managed-video-test-{}", Uuid::new_v4());
            let path = Config::path(format!("peers/{id}.toml"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            let mut handler = LoginConfigHandler {
                id,
                conn_type: ConnType::DEFAULT_CONN,
                direct: Some(true),
                ..Default::default()
            };
            handler.config = PeerConfig::load(&handler.id);
            (handler, Self(path))
        }

        fn read(&self) -> hbb_common::toml::Table {
            hbb_common::toml::from_str(&fs::read_to_string(&self.0).unwrap()).unwrap()
        }
    }

    impl Drop for PeerFile {
        fn drop(&mut self) {
            fs::remove_file(&self.0).ok();
        }
    }

    fn policy(defaults: Value, enforced: Value) -> DisplayRules {
        let scoped = |values: Value| {
            values
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        json!({"value": value, "scope": {"kind": "global", "id": "all"}}),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
        };
        DisplayRules::from_snapshot(Some(
            serde_json::from_value(json!({
                "schema_version": 1,
                "authority": "https://policy.example",
                "device_guid": "test-device",
                "enrollment_id": "test-enrollment",
                "revision": "1",
                "disposition": "active",
                "catalog_sha256": "test-catalog",
                "defaults": scoped(defaults),
                "enforced": scoped(enforced),
            }))
            .unwrap(),
        ))
    }

    #[test]
    fn managed_video_custom_login_and_edits_preserve_other_leaves() {
        let rules = policy(
            json!({"custom-image-quality": 155, "custom-fps": 90, "image-quality": "low"}),
            json!({}),
        );
        let (mut handler, peer) = PeerFile::start(
            "image_quality = \"best\"\ncustom_image_quality = [100, 200]\n[options]\nneighbor = \"keep\"\n",
        );
        handler.capture_peer_display_with_rules(&rules);
        let login = handler
            .get_option_message_with_display(false, &rules)
            .unwrap();
        assert_eq!(login.image_quality.enum_value(), Ok(ImageQuality::Best));
        assert_eq!((login.custom_image_quality, login.custom_fps), (0, 0));

        let (saved, message) = handler.save_image_quality_with_display("custom".into(), &rules);
        assert!(saved);
        let message = message.unwrap();
        let option = message.misc().option();
        assert_eq!(
            (option.custom_image_quality, option.custom_fps),
            (155 << 8, 90)
        );
        let raw = peer.read();
        assert_eq!(raw["image_quality"].as_str(), Some("custom"));
        assert_eq!(raw["custom_image_quality"].as_array().unwrap().len(), 2);
        assert!(!raw["options"]
            .as_table()
            .unwrap()
            .contains_key(CustomFps.key()));

        handler.direct = Some(false);
        let login = handler
            .get_option_message_with_display(false, &rules)
            .unwrap();
        let (quality, fps) = if crate::using_public_server() {
            (50, 30)
        } else {
            (155, 90)
        };
        assert_eq!(
            (login.custom_image_quality, login.custom_fps),
            (quality << 8, fps)
        );
        assert_eq!(handler.get_option(CustomFps.key()), "90");

        handler.direct = Some(true);
        let edited = handler.edit_custom_quality(&rules, 125).unwrap();
        assert_eq!(edited.misc().option().custom_image_quality, 125 << 8);
        assert_eq!(edited.misc().option().custom_fps, 0);
        let raw = peer.read();
        assert!(!raw["options"]
            .as_table()
            .unwrap()
            .contains_key(CustomFps.key()));
        assert_eq!(
            raw["custom_image_quality"].as_array().unwrap()[0].as_integer(),
            Some(125)
        );
        let edited = handler.save_custom_fps_with_rules(&rules, 45).unwrap();
        assert_eq!(edited.misc().option().custom_fps, 45);
        let raw = peer.read();
        assert_eq!(
            raw["custom_image_quality"].as_array().unwrap()[0].as_integer(),
            Some(125)
        );
        assert_eq!(raw["options"][CustomFps.key()].as_str(), Some("45"));

        let locked = policy(json!({}), json!({"custom-fps": 120}));
        assert!(handler.save_custom_fps_with_rules(&locked, 60).is_none());
        assert_eq!(peer.read(), raw);
        fs::write(&peer.0, b"[invalid").unwrap();
        assert!(handler.save_custom_fps_with_rules(&rules, 60).is_none());
        assert_eq!(fs::read(&peer.0).unwrap(), b"[invalid");
        assert_eq!(handler.get_option(CustomFps.key()), "45");
        assert_eq!(*handler.custom_fps.lock().unwrap(), Some(45));

        fs::write(&peer.0, "image_quality = \"custom\"\n[options]\n").unwrap();
        handler.capture_peer_display_with_rules(&policy(
            json!({"custom-image-quality": 155}),
            json!({}),
        ));
        assert_eq!(*handler.custom_fps.lock().unwrap(), None);
        handler.config = handler.load_config();
        let login = handler
            .get_option_message_with_display(false, &DisplayRules::default())
            .unwrap();
        assert_eq!(
            (login.custom_image_quality, login.custom_fps),
            (155 << 8, 0)
        );
        fs::write(
            &peer.0,
            "image_quality = \"custom\"\n[options]\ncustom-fps = \"75.0\"\n",
        )
        .unwrap();
        handler.config = handler.load_config();
        let login = handler
            .get_option_message_with_display(false, &DisplayRules::default())
            .unwrap();
        assert_eq!(login.custom_fps, 75);

        let (saved, preset) = handler.save_image_quality_with_display("low".into(), &rules);
        assert!(saved);
        let preset = preset.unwrap();
        assert_eq!(
            preset.misc().option().image_quality.enum_value(),
            Ok(ImageQuality::Low)
        );
        assert_eq!(preset.misc().option().custom_image_quality, 0);
        assert_eq!(preset.misc().option().custom_fps, 0);
        let edited = handler.edit_custom_quality(&rules, 150).unwrap();
        assert_eq!(edited.misc().option().custom_image_quality, 150 << 8);
        let raw = peer.read();
        assert_eq!(raw["image_quality"].as_str(), Some("custom"));
        assert_eq!(
            raw["custom_image_quality"].as_array().unwrap()[0].as_integer(),
            Some(150)
        );
    }

    #[test]
    fn managed_video_decode_offers_preserve_the_capability_probe() {
        let (mut handler, _peer) =
            PeerFile::start("[options]\ncodec-preference = \"vp9\"\ni444 = \"Y\"\n");
        handler.mark_unsupported.push(CodecFormat::VP8);
        let rules = policy(json!({}), json!({"codec-preference": "vp8"}));
        handler.capture_peer_display_with_rules(&rules);
        let mut expected = Decoder::supported_decodings(
            Some(&handler.id),
            use_texture_render(),
            handler.adapter_luid,
            &handler.mark_unsupported,
        );
        assert_eq!(expected.ability_vp8, 0);
        assert_eq!(expected.prefer_chroma.enum_value(), Ok(Chroma::I444));
        expected.prefer = PreferCodec::VP8.into();
        let initial = handler
            .get_option_message_with_display(false, &rules)
            .unwrap();
        assert_eq!(initial.supported_decoding.as_ref(), Some(&expected));
        let repeated = handler.update_supported_decodings();
        assert_eq!(
            repeated.misc().option().supported_decoding.as_ref(),
            Some(&expected)
        );

        let rules = policy(json!({}), json!({"i444": false}));
        handler.capture_peer_display_with_rules(&rules);
        expected.prefer = PreferCodec::VP9.into();
        expected.prefer_chroma = Chroma::I420.into();
        let initial = handler
            .get_option_message_with_display(false, &rules)
            .unwrap();
        assert_eq!(initial.supported_decoding.as_ref(), Some(&expected));
        let repeated = handler.update_supported_decodings();
        assert_eq!(
            repeated.misc().option().supported_decoding.as_ref(),
            Some(&expected)
        );
    }
}
