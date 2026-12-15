//! Transmission modes and how to choose one.

use h221::{Allocation, BasCode};

use crate::caps::CapabilitySet;
use crate::codes::*;

/// Audio coding in framed mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioMode {
    Off,
    /// G.711 A-law in bits 1-7 (mode 0F).
    G711A,
    /// G.711 mu-law in bits 1-7.
    G711U,
    /// G.722 at 56 kbit/s (mode 2).
    G722_56,
    /// G.722 at 48 kbit/s (mode 3).
    G722_48,
    /// G.728 at 16 kbit/s.
    G728,
}

impl AudioMode {
    /// Bit positions per octet of the initial channel.
    pub fn bits(self) -> u8 {
        match self {
            AudioMode::Off => 0,
            AudioMode::G711A | AudioMode::G711U | AudioMode::G722_56 => 7,
            AudioMode::G722_48 => 6,
            AudioMode::G728 => 2,
        }
    }

    pub fn command(self) -> BasCode {
        match self {
            AudioMode::Off => AUDIO_OFF_F,
            AudioMode::G711A => AUDIO_ALAW_0F,
            AudioMode::G711U => AUDIO_ULAW_0F,
            AudioMode::G722_56 => AUDIO_G722_56,
            AudioMode::G722_48 => AUDIO_G722_48,
            AudioMode::G728 => AUDIO_G728,
        }
    }

    /// The framed audio mode a command selects. Unframed and reserved codes
    /// give `None`.
    pub fn from_command(code: BasCode) -> Option<Self> {
        Some(match code {
            AUDIO_OFF_F => AudioMode::Off,
            AUDIO_ALAW_0F => AudioMode::G711A,
            AUDIO_ULAW_0F => AudioMode::G711U,
            AUDIO_G722_56 => AudioMode::G722_56,
            AUDIO_G722_48 => AudioMode::G722_48,
            AUDIO_G728 => AudioMode::G728,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoMode {
    Off,
    H261,
}

/// What one direction of a call carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode {
    pub audio: AudioMode,
    pub video: VideoMode,
    /// Number of 64 kbit/s channels in use (transfer rate).
    pub channels: u8,
}

impl Mode {
    /// Mode 0F: framed G.711 A-law on one channel, no video. Every call
    /// starts here.
    pub const INITIAL: Mode = Mode {
        audio: AudioMode::G711A,
        video: VideoMode::Off,
        channels: 1,
    };

    /// The H.221 multiplex for this mode.
    pub fn allocation(&self) -> Allocation {
        Allocation {
            audio_bits: self.audio.bits(),
            video: self.video == VideoMode::H261,
            video_in_initial: true,
            ecs: false,
            channels: usize::from(self.channels),
        }
    }

    /// Video bit rate in bit/s.
    pub fn video_rate(&self) -> usize {
        self.allocation().video_rate()
    }

    /// The commands that select this mode, starting from `from`. When the
    /// rate goes up it is sent first, and when it goes down last, so the
    /// mode never needs more channels than are in use.
    pub fn commands_from(&self, from: &Mode) -> Vec<BasCode> {
        let rate_cmd = rate(self.channels);
        let audio = self.audio.command();
        let video = match self.video {
            VideoMode::Off => VIDEO_OFF,
            VideoMode::H261 => VIDEO_H261,
        };
        let mut v = if self.channels >= from.channels {
            vec![rate_cmd, audio, video]
        } else {
            vec![video, audio, rate_cmd]
        };
        if from.video != VideoMode::Off && self.video == VideoMode::Off {
            // H.242 §15 b): video-off is preceded by freeze-picture.
            let at = v
                .iter()
                .position(|&c| c == VIDEO_OFF)
                .expect("video command present");
            v.insert(at, VCF);
        }
        v
    }

    /// The commands that describe this mode, for repeating while idle.
    pub fn commands(&self) -> Vec<BasCode> {
        self.commands_from(self)
    }

    /// Applies a received or sent command. Returns true if it is a mode
    /// command (whether or not it changed anything).
    pub fn apply(&mut self, code: BasCode) -> bool {
        if let Some(a) = AudioMode::from_command(code) {
            self.audio = a;
            return true;
        }
        match code {
            VIDEO_OFF => self.video = VideoMode::Off,
            VIDEO_H261 => self.video = VideoMode::H261,
            c if c.0 >> 5 == 0b001 && c.value() <= 5 => self.channels = c.value() + 1,
            _ => return false,
        }
        true
    }
}

/// How to choose a mode when both ends allow several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preferences {
    /// Audio modes, best first.
    pub audio: Vec<AudioMode>,
    /// Whether to send video when both ends can.
    pub video: bool,
    /// Video is only worth sending above this rate (bit/s).
    pub min_video_rate: usize,
    /// Transmit the audio mode the far end transmits, when both ends can
    /// and video still fits. Terminals such as the Vision 600 expect
    /// symmetric audio: a user's audio change reverts after about 2 s if
    /// the far end does not follow.
    pub follow_remote_audio: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            audio: vec![
                AudioMode::G728,
                AudioMode::G722_48,
                AudioMode::G722_56,
                AudioMode::G711A,
                AudioMode::G711U,
            ],
            video: true,
            min_video_rate: 32_000,
            follow_remote_audio: true,
        }
    }
}

/// Like [`select_mode`], but takes the far end's transmitted audio mode
/// `remote_audio` (Off included, while video is on) when following it is
/// preferred, both ends can receive it, and video still has some room.
pub fn select_mode_following(
    local: &CapabilitySet,
    remote: &CapabilitySet,
    prefs: &Preferences,
    channels_up: u8,
    remote_audio: Option<AudioMode>,
) -> Mode {
    let m = select_mode(local, remote, prefs, channels_up);
    let Some(remote_audio) = remote_audio else {
        return m;
    };
    if !prefs.follow_remote_audio
        || remote_audio == m.audio
        || (remote_audio == AudioMode::Off && m.video == VideoMode::Off)
        || !(local.supports_audio(remote_audio) && remote.supports_audio(remote_audio))
    {
        return m;
    }
    let f = Mode {
        audio: remote_audio,
        ..m
    };
    // The far end chose this, so any room left for video will do (G.722
    // at 56k on one B leaves 6.4 kbit/s); only a mode with none is refused.
    if f.video != VideoMode::Off && f.video_rate() == 0 {
        return m;
    }
    f
}

/// Chooses the mode to transmit, given what both ends can receive and how
/// many channels are up. The mode must be within the far end's
/// capabilities; it is also kept within our own so that both directions
/// can be symmetric.
///
/// Video wins over audio quality: the first preferred audio mode that
/// leaves at least `min_video_rate` for video is taken. If none does, the
/// call is audio only with the first preferred audio mode both ends have.
pub fn select_mode(
    local: &CapabilitySet,
    remote: &CapabilitySet,
    prefs: &Preferences,
    channels_up: u8,
) -> Mode {
    let channels = local.channels.min(remote.channels).min(channels_up).max(1);
    let video_possible = prefs.video && local.h261.is_some() && remote.h261.is_some();
    let attempts: &[bool] = if video_possible {
        &[true, false]
    } else {
        &[false]
    };
    for &video in attempts {
        for &audio in &prefs.audio {
            if !(local.supports_audio(audio) && remote.supports_audio(audio)) {
                continue;
            }
            let m = Mode {
                audio,
                video: if video {
                    VideoMode::H261
                } else {
                    VideoMode::Off
                },
                channels,
            };
            if video && m.video_rate() < prefs.min_video_rate {
                continue;
            }
            return m;
        }
    }
    Mode {
        channels,
        ..Mode::INITIAL
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::{AudioCaps, H261Caps};

    fn caps(g728: bool, channels: u8) -> CapabilitySet {
        CapabilitySet {
            audio: AudioCaps {
                alaw: true,
                g722_48: true,
                g728,
                ..Default::default()
            },
            channels,
            h261: Some(H261Caps {
                qcif_mpi: 1,
                cif_mpi: Some(2),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn g728_gives_video_on_one_channel() {
        let m = select_mode(&caps(true, 2), &caps(true, 2), &Preferences::default(), 1);
        assert_eq!(
            m,
            Mode {
                audio: AudioMode::G728,
                video: VideoMode::H261,
                channels: 1
            }
        );
        assert_eq!(m.video_rate(), 46_400);
    }

    #[test]
    fn without_g728_one_channel_is_audio_only() {
        let m = select_mode(&caps(false, 2), &caps(true, 2), &Preferences::default(), 1);
        assert_eq!(m.video, VideoMode::Off);
        assert_eq!(m.audio, AudioMode::G722_48);
        let m = select_mode(&caps(false, 2), &caps(true, 2), &Preferences::default(), 2);
        assert_eq!(m.video, VideoMode::H261);
        assert_eq!(m.channels, 2);
        assert_eq!(m.video_rate(), 76_800);
    }

    #[test]
    fn apply_tracks_commands() {
        let mut m = Mode::INITIAL;
        let target = Mode {
            audio: AudioMode::G728,
            video: VideoMode::H261,
            channels: 2,
        };
        for c in target.commands_from(&m) {
            assert!(m.apply(c));
        }
        assert_eq!(m, target);
        assert!(!m.apply(VCU));
        assert_eq!(target.commands_from(&target)[0], rate(2));
        assert_eq!(Mode::INITIAL.commands_from(&target)[..2], [VCF, VIDEO_OFF]);
    }

    #[test]
    fn follows_remote_audio_while_video_has_room() {
        let both = caps(true, 2);
        let p = Preferences::default();
        // 2B: G.722 leaves plenty for video, so it is followed.
        let m = select_mode_following(&both, &both, &p, 2, Some(AudioMode::G722_56));
        assert_eq!(m.audio, AudioMode::G722_56);
        assert_eq!(m.video, VideoMode::H261);
        // 1B: G.722 at 56k leaves a little room for video, so it is
        // followed even below `min_video_rate`.
        let m = select_mode_following(&both, &both, &p, 1, Some(AudioMode::G722_56));
        assert_eq!(m.audio, AudioMode::G722_56);
        assert_eq!(m.video, VideoMode::H261);
        // Not following: our own choice.
        let m = select_mode_following(&both, &both, &p, 1, None);
        assert_eq!(m.audio, AudioMode::G728);
        // Audio off, all of the line for video.
        let m = select_mode_following(&both, &both, &p, 2, Some(AudioMode::Off));
        assert_eq!(m.audio, AudioMode::Off);
        assert_eq!(m.video, VideoMode::H261);
        // Off by preference.
        let p = Preferences {
            follow_remote_audio: false,
            ..Preferences::default()
        };
        let m = select_mode_following(&both, &both, &p, 2, Some(AudioMode::G722_56));
        assert_eq!(m.audio, AudioMode::G728);
    }
}
