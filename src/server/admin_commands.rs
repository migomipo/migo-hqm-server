use crate::server::ban::{Ban, BanCheckResponse};
use crate::server::{HQMServer, ServerExit};

use crate::game::{PlayerId, PlayerIndex, who};
use crate::gamemode::{ExitReason, GameEndReason, GameMode};
use crate::players::{MuteStatus, PlayerListExt, ServerPlayerData};
use crate::{ReplayRecording, RestartMethod};
use jiff::{SignedDuration, Timestamp};
use std::fmt::{self, Display};
use std::net::IpAddr;
use std::str::FromStr;
use tracing::info;

/// What /kick, /ban and their versions that match names do to the players they pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Removal {
    Kick,
    /// A ban for a time, or until it is removed.
    Ban(Option<BanLength>),
}

/// How long a ban made with /ban lasts: a number of minutes, hours, days or weeks, written like
/// 30m, 12h, 7d or 2w. It is at most 100 years.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BanLength {
    amount: u32,
    unit: char,
}

impl BanLength {
    const MAX_SECONDS: i64 = 100 * 365 * 24 * 60 * 60;

    fn unit_seconds(unit: char) -> Option<i64> {
        match unit {
            'm' => Some(60),
            'h' => Some(60 * 60),
            'd' => Some(24 * 60 * 60),
            'w' => Some(7 * 24 * 60 * 60),
            _ => None,
        }
    }

    pub(crate) fn duration(self) -> SignedDuration {
        let unit_seconds = Self::unit_seconds(self.unit).unwrap_or_default();
        SignedDuration::from_secs(i64::from(self.amount) * unit_seconds)
    }
}

impl FromStr for BanLength {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let unit = s.chars().last().ok_or(())?;
        let unit_seconds = Self::unit_seconds(unit).ok_or(())?;
        let amount: u32 = s[..s.len() - unit.len_utf8()].parse().map_err(|_| ())?;
        if amount == 0 || i64::from(amount) * unit_seconds > Self::MAX_SECONDS {
            return Err(());
        }
        Ok(Self { amount, unit })
    }
}

impl Display for BanLength {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.amount, self.unit)
    }
}

impl HQMServer {
    pub(crate) fn mute_player(
        &mut self,
        admin_player_id: PlayerId,
        mute_player_index: PlayerIndex,
    ) {
        if let Some(admin_player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            let admin_player_name = admin_player.player_name.clone();

            if let Some((mute_player_id, mute_player)) = self
                .state
                .player_message_state
                .players
                .get_player_mut_by_index(mute_player_index)
            {
                mute_player.is_muted = MuteStatus::Muted;
                info!(
                    "{} muted {}",
                    who(&admin_player_name, admin_player_id),
                    who(&mute_player.player_name, mute_player_id)
                );
                let msg = format!("{} muted by {}", mute_player.player_name, admin_player_name);
                self.state.player_message_state.add_server_chat_message(msg);
            }
        }
    }

    pub(crate) fn unmute_player(
        &mut self,
        admin_player_id: PlayerId,
        mute_player_index: PlayerIndex,
    ) {
        if let Some(admin_player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            let admin_player_name = admin_player.player_name.clone();

            if let Some((mute_player_id, mute_player)) = self
                .state
                .player_message_state
                .players
                .get_player_mut_by_index(mute_player_index)
            {
                let old_status = mute_player.is_muted;
                mute_player.is_muted = MuteStatus::NotMuted;
                info!(
                    "{} unmuted {}",
                    who(&admin_player_name, admin_player_id),
                    who(&mute_player.player_name, mute_player_id)
                );
                let msg = format!(
                    "{} unmuted by {}",
                    mute_player.player_name, admin_player_name
                );
                if old_status == MuteStatus::Muted {
                    self.state.player_message_state.add_server_chat_message(msg);
                } else {
                    self.state
                        .player_message_state
                        .add_directed_server_chat_message(msg, admin_player_id);
                }
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn shadowmute_player(
        &mut self,
        admin_player_id: PlayerId,
        mute_player_index: PlayerIndex,
    ) {
        if let Some(admin_player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            let admin_player_name = admin_player.player_name.clone();

            if let Some((mute_player_id, mute_player)) = self
                .state
                .player_message_state
                .players
                .get_player_mut_by_index(mute_player_index)
            {
                let old_status = mute_player.is_muted;
                mute_player.is_muted = MuteStatus::ShadowMuted;
                info!(
                    "{} shadowmuted {}",
                    who(&admin_player_name, admin_player_id),
                    who(&mute_player.player_name, mute_player_id)
                );
                let msg = format!(
                    "{} shadowmuted by {}",
                    mute_player.player_name, admin_player_name
                );
                if old_status == MuteStatus::Muted {
                    // Fake "unmuting" message
                    let msg = format!(
                        "{} unmuted by {}",
                        mute_player.player_name, admin_player_name
                    );
                    self.state
                        .player_message_state
                        .add_directed_server_chat_message(msg, mute_player_id);
                }
                self.state
                    .player_message_state
                    .add_directed_server_chat_message(msg, admin_player_id);
            }
        }
    }

    pub(crate) fn mute_chat(&mut self, admin_player_id: PlayerId) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            self.is_muted = true;

            let msg = format!("Chat muted by {}", player.player_name);
            info!("{} muted chat", who(&player.player_name, admin_player_id));
            self.state.player_message_state.add_server_chat_message(msg);
        }
    }

    pub(crate) fn unmute_chat(&mut self, admin_player_id: PlayerId) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            self.is_muted = false;

            let msg = format!("Chat unmuted by {}", player.player_name);
            info!("{} unmuted chat", who(&player.player_name, admin_player_id));

            self.state.player_message_state.add_server_chat_message(msg);
        }
    }

    pub(crate) fn admin_login(&mut self, player_id: PlayerId, password: &str) {
        if let Some(player) = self
            .state
            .player_message_state
            .players
            .get_player_mut(player_id)
        {
            // An empty password counts as none, so a bare /admin can never log in
            let configured_password = self.config.password.as_deref().filter(|x| !x.is_empty());
            let msg = if player.is_admin {
                "You are already logged in as administrator"
            } else if configured_password.is_none() {
                "Administrator login is disabled on this server"
            } else if configured_password == Some(password) {
                player.is_admin = true;
                info!("{} is now admin", who(&player.player_name, player_id));
                "Successfully logged in as administrator"
            } else {
                info!(
                    "{} tried to become admin, entered wrong password",
                    who(&player.player_name, player_id)
                );
                "Wrong administrator password"
            };
            self.state
                .player_message_state
                .add_directed_server_chat_message(msg, player_id);
        }
    }

    pub(crate) fn restart_server(&mut self, admin_player_id: PlayerId) {
        let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        else {
            return;
        };
        if self.exit_requested.is_some() {
            return;
        }
        match self.config.restart {
            RestartMethod::Exit => {
                info!(
                    "{} started server restart",
                    who(&player.player_name, admin_player_id)
                );
                let msg = format!("{} started server restart", player.player_name);
                self.state.player_message_state.add_server_chat_message(msg);
                self.exit_requested = Some(ServerExit::Restart);
            }
            RestartMethod::Unavailable => {
                self.state
                    .player_message_state
                    .add_directed_server_chat_message(
                        "Restart is not available on this server",
                        admin_player_id,
                    );
            }
        }
    }

    pub(crate) fn kick_all_matching<B: GameMode>(
        &mut self,
        admin_player_id: PlayerId,
        kick_player_name: &str,
        removal: Removal,
        behaviour: &mut B,
    ) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            let admin_player_name = player.player_name.clone();

            enum Matching<'a> {
                StartsWith(&'a str),
                EndsWith(&'a str),
                Contains(&'a str),
                Equals(&'a str),
            }

            impl<'a> Matching<'a> {
                fn is_matching(&self, player_name: &str) -> bool {
                    let player_name = player_name.to_lowercase();
                    match self {
                        Matching::StartsWith(s) => player_name.starts_with(s),
                        Matching::EndsWith(s) => player_name.ends_with(s),
                        Matching::Contains(s) => player_name.contains(s),
                        Matching::Equals(s) => player_name == *s,
                    }
                }
            }

            // Names match case-insensitively, and % is a wildcard at the start or end.
            let pattern = kick_player_name.to_lowercase();
            let (pattern, any_start) = match pattern.strip_prefix('%') {
                Some(rest) => (rest, true),
                None => (pattern.as_str(), false),
            };
            let (pattern, any_end) = match pattern.strip_suffix('%') {
                Some(rest) => (rest, true),
                None => (pattern, false),
            };
            let matching = match (any_start, any_end) {
                (true, true) => Matching::Contains(pattern),
                (true, false) => Matching::EndsWith(pattern),
                (false, true) => Matching::StartsWith(pattern),
                (false, false) => Matching::Equals(pattern),
            };

            let kick_player_list: Vec<_> = self
                .state
                .player_message_state
                .players
                .iter_players()
                .filter_map(|(player_index, player)| {
                    if let ServerPlayerData::NetworkPlayer { data } = &player.data
                        && matching.is_matching(&player.player_name)
                    {
                        return Some((player_index, player.player_name.clone(), data.addr));
                    }
                    None
                })
                .collect();

            if !kick_player_list.is_empty() {
                for (player_id, player_name, player_addr) in kick_player_list {
                    if player_id != admin_player_id {
                        self.remove_picked_player(
                            (admin_player_id, &admin_player_name),
                            (player_id, &player_name, player_addr.ip()),
                            removal,
                            behaviour,
                        );
                    } else {
                        self.cannot_remove_yourself(admin_player_id, removal);
                    }
                }
            } else {
                match matching {
                    Matching::Equals(_) => {
                        // full string
                        let msg = format!("No player names match {kick_player_name}");
                        self.state
                            .player_message_state
                            .add_directed_server_chat_message(msg, admin_player_id);
                    }
                    Matching::StartsWith(_) => {
                        // begins with%
                        let msg = format!("No player names begin with {kick_player_name}");
                        self.state
                            .player_message_state
                            .add_directed_server_chat_message(msg, admin_player_id);
                    }
                    Matching::EndsWith(_) => {
                        // %ends with
                        let msg = format!("No player names end with {kick_player_name}");
                        self.state
                            .player_message_state
                            .add_directed_server_chat_message(msg, admin_player_id);
                    }
                    Matching::Contains(_) => {
                        // %contains%
                        let msg = format!("No player names contain {kick_player_name}");
                        self.state
                            .player_message_state
                            .add_directed_server_chat_message(msg, admin_player_id);
                    }
                }
            }
        }
    }

    pub(crate) fn kick_player<B: GameMode>(
        &mut self,
        admin_player_id: PlayerId,
        kick_player_index: PlayerIndex,
        removal: Removal,
        behaviour: &mut B,
    ) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            let admin_player_name = player.player_name.clone();

            if kick_player_index != admin_player_id.index {
                if let Some((kick_player_id, kick_player)) = self
                    .state
                    .player_message_state
                    .players
                    .get_player_by_index(kick_player_index)
                    && let ServerPlayerData::NetworkPlayer { data } = &kick_player.data
                {
                    let kick_player_name = kick_player.player_name.clone();
                    let kick_ip = data.addr.ip();
                    self.remove_picked_player(
                        (admin_player_id, &admin_player_name),
                        (kick_player_id, &kick_player_name, kick_ip),
                        removal,
                        behaviour,
                    );
                }
            } else {
                self.cannot_remove_yourself(admin_player_id, removal);
            }
        }
    }

    /// Kicks or bans a player whom an admin picked, and tells everyone.
    fn remove_picked_player<B: GameMode>(
        &mut self,
        (admin_player_id, admin_player_name): (PlayerId, &str),
        (player_id, player_name, ip_addr): (PlayerId, &str, IpAddr),
        removal: Removal,
        behaviour: &mut B,
    ) {
        behaviour.before_player_exit(&mut self.context(), player_id, ExitReason::AdminKicked);
        self.state.remove_player(player_id, true);

        let admin = who(admin_player_name, admin_player_id);
        let player = who(player_name, player_id);
        let msg = match removal {
            Removal::Kick => {
                info!("{admin} kicked {player}");
                format!("{player_name} kicked by {admin_player_name}")
            }
            Removal::Ban(length) => {
                let time = Timestamp::now();
                // A ban length is at most 100 years, so this does not overflow.
                let until = length.and_then(|length| time.checked_add(length.duration()).ok());
                self.ban.ban_ip(
                    ip_addr,
                    &Ban {
                        player_name: player_name.to_owned(),
                        banned_by: admin_player_name.to_owned(),
                        time,
                        until,
                    },
                );
                let for_length = length
                    .map(|length| format!(" for {length}"))
                    .unwrap_or_default();
                info!("{admin} banned {player} from {ip_addr}{for_length}");
                format!("{player_name} banned by {admin_player_name}{for_length}")
            }
        };
        self.state.player_message_state.add_server_chat_message(msg);
    }

    fn cannot_remove_yourself(&mut self, admin_player_id: PlayerId, removal: Removal) {
        let msg = match removal {
            Removal::Kick => "You cannot kick yourself",
            Removal::Ban(_) => "You cannot ban yourself",
        };
        self.state
            .player_message_state
            .add_directed_server_chat_message(msg, admin_player_id);
    }

    /// Removes the bans of an address. Addresses are only shown to the admin, not to everyone.
    pub(crate) fn unban(&mut self, admin_player_id: PlayerId, ip_addr: IpAddr) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            let admin = who(&player.player_name, admin_player_id).to_string();
            let msg = if self.ban.check_ip_banned(ip_addr) == BanCheckResponse::Allowed {
                format!("{ip_addr} is not banned")
            } else {
                self.ban.unban_ip(ip_addr);
                info!("{admin} unbanned {ip_addr}");
                format!("{ip_addr} unbanned")
            };
            self.state
                .player_message_state
                .add_directed_server_chat_message(msg, admin_player_id);
        }
    }

    /// Tells an admin how to use a command they got wrong.
    pub(crate) fn command_usage(&mut self, admin_player_id: PlayerId, usage: &'static str) {
        if self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
            .is_some()
        {
            self.state
                .player_message_state
                .add_directed_server_chat_message(usage, admin_player_id);
        }
    }

    pub(crate) fn clear_bans(&mut self, admin_player_id: PlayerId) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            self.ban.clear_all_bans();
            info!("{} cleared bans", who(&player.player_name, admin_player_id));

            let msg = format!("Bans cleared by {}", player.player_name);
            self.state.player_message_state.add_server_chat_message(msg);
        }
    }

    /// Ends the current game. The new game starts once the command has been handled.
    pub(crate) fn reset_game(&mut self, admin_player_id: PlayerId) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            let name = player.player_name.clone();
            info!("{} reset game", who(&name, admin_player_id));
            self.context().new_game();
            self.new_game_requested = Some(GameEndReason::AdminReset);
            let msg = format!("Game reset by {name}");
            self.state.player_message_state.add_server_chat_message(msg);
        }
    }

    pub fn set_recording(&mut self, admin_player_id: PlayerId, rule: &str) {
        if let Some(player) = self
            .state
            .player_message_state
            .check_admin_or_deny(admin_player_id)
        {
            match rule {
                "on" => {
                    self.config.recording_enabled = ReplayRecording::On;

                    info!(
                        "{} enabled replays",
                        who(&player.player_name, admin_player_id)
                    );
                    let msg = format!("Replays enabled by {}", player.player_name);

                    self.state.player_message_state.add_server_chat_message(msg);
                }
                "off" => {
                    self.config.recording_enabled = ReplayRecording::Off;

                    info!(
                        "{} disabled replay recording",
                        who(&player.player_name, admin_player_id)
                    );
                    let msg = format!("Replays disabled by {}", player.player_name);

                    self.state.player_message_state.add_server_chat_message(msg);
                }
                "standby" => {
                    self.config.recording_enabled = ReplayRecording::Standby;

                    info!(
                        "{} enabled standby replay recording",
                        who(&player.player_name, admin_player_id)
                    );
                    let msg = format!("Standby replay recording enabled by {}", player.player_name);

                    self.state.player_message_state.add_server_chat_message(msg);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamemode::standard_match::test_game::{MatchGame, match_server};
    use crate::gamemode::util::SpawnPoint;
    use crate::gamemode::warmup::PermanentWarmup;
    use crate::server::test_server::TestServer;
    use glam::Vec3;

    #[test]
    fn admin_logs_in_with_the_right_password() {
        let mut t = match_server();
        t.server.config.password = Some("secret".to_owned());
        let player = t.join("player");
        t.take_messages(player);
        t.chat(player, "/admin wrong");
        assert_eq!(t.take_chats(player), ["Wrong administrator password"]);
        t.chat(player, "/admin secret");
        assert_eq!(
            t.take_chats(player),
            ["Successfully logged in as administrator"]
        );
        t.chat(player, "/mutechat");
        assert_eq!(t.take_chats(player), ["Chat muted by player"]);
    }

    #[test]
    fn admin_login_is_disabled_without_a_password() {
        for password in [None, Some(String::new())] {
            let mut t = match_server();
            t.server.config.password = password;
            let player = t.join("player");
            t.take_messages(player);
            t.chat(player, "/admin");
            assert_eq!(
                t.take_chats(player),
                ["Administrator login is disabled on this server"]
            );
            t.chat(player, "/mutechat");
            assert_eq!(
                t.take_chats(player),
                ["Please log in before using that command"]
            );
        }
    }

    #[test]
    fn kick_removes_a_player() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        let kicked = t.join("kicked");
        t.take_messages(admin);
        t.chat(admin, "/kick 1");
        assert!(t.ctx().players.get(kicked).is_none());
        assert!(
            t.take_chats(admin)
                .contains(&"kicked kicked by admin".to_owned())
        );
    }

    #[test]
    fn ban_kicks_and_bans_until_clearbans() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        let banned = t.join("banned");
        t.chat(admin, "/ban 1");
        assert!(t.ctx().players.get(banned).is_none());
        // Test players all connect from 127.0.0.1, so nobody else can join while it is banned.
        assert!(t.try_join("again").is_none());
        t.chat(admin, "/clearbans");
        assert!(t.try_join("again").is_some());
    }

    #[test]
    fn ban_lengths_are_parsed() {
        let length = |s: &str| s.parse::<BanLength>().map(|length| length.duration());
        assert_eq!(length("30m"), Ok(SignedDuration::from_mins(30)));
        assert_eq!(length("12h"), Ok(SignedDuration::from_hours(12)));
        assert_eq!(length("7d"), Ok(SignedDuration::from_hours(7 * 24)));
        assert_eq!(length("2w"), Ok(SignedDuration::from_hours(14 * 24)));
        assert_eq!(
            length("5200w"),
            Ok(SignedDuration::from_hours(5200 * 7 * 24))
        );
        for bad in [
            "",
            "m",
            "0h",
            "12",
            "12s",
            "1.5h",
            "-1d",
            "1d2h",
            "5300w",
            "4294967295w",
        ] {
            assert_eq!(length(bad), Err(()), "{bad}");
        }
    }

    #[test]
    fn ban_can_be_for_a_time() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        let banned = t.join("banned");
        t.take_chats(admin);
        t.chat(admin, "/ban 1 30m");
        assert!(t.ctx().players.get(banned).is_none());
        assert!(t.try_join("again").is_none());
        assert_eq!(t.take_chats(admin), ["banned banned by admin for 30m"]);
    }

    #[test]
    fn ban_with_wrong_arguments_shows_its_usage() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        let player = t.join("player");
        t.take_chats(admin);
        for command in ["/ban", "/ban 1 forever", "/ban 1 30m extra"] {
            t.chat(admin, command);
            assert_eq!(
                t.take_chats(admin),
                ["Usage: /ban <id> [duration], with a duration like 30m, 12h, 7d or 2w"],
                "{command}"
            );
        }
        assert!(t.ctx().players.get(player).is_some());
    }

    #[test]
    fn unban_removes_a_ban_and_tells_only_the_admin() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        t.join("banned");
        let watcher = t.join_admin("watcher");
        t.chat(admin, "/ban 1");
        t.take_chats(admin);
        t.take_chats(watcher);

        t.chat(admin, "/unban 127.0.0.1");
        assert_eq!(t.take_chats(admin), ["127.0.0.1 unbanned"]);
        assert!(t.take_chats(watcher).is_empty());
        assert!(t.try_join("again").is_some());
        t.take_chats(admin);

        t.chat(admin, "/unban 127.0.0.1");
        assert_eq!(t.take_chats(admin), ["127.0.0.1 is not banned"]);
        t.chat(admin, "/unban someone");
        assert_eq!(t.take_chats(admin), ["Usage: /unban <address>"]);
    }

    #[test]
    fn unban_needs_an_admin() {
        let mut t = match_server();
        let player = t.join("player");
        let ip_addr: IpAddr = "10.0.0.1".parse().unwrap();
        t.server.ban.ban_ip(
            ip_addr,
            &Ban {
                player_name: "banned".to_owned(),
                banned_by: "admin".to_owned(),
                time: Timestamp::now(),
                until: None,
            },
        );
        t.take_chats(player);
        t.chat(player, "/unban 10.0.0.1");
        assert_ne!(t.take_chats(player), ["10.0.0.1 unbanned"]);
        assert_eq!(
            t.server.ban.check_ip_banned(ip_addr),
            BanCheckResponse::Banned
        );
    }

    #[test]
    fn mute_and_unmute_a_player() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        let player = t.join("player");
        t.chat(admin, "/mute 1");
        t.take_messages(admin);
        t.chat(player, "hello");
        assert!(!t.take_chats(admin).contains(&"hello".to_owned()));
        t.chat(admin, "/unmute 1");
        t.chat(player, "hello again");
        assert!(t.take_chats(admin).contains(&"hello again".to_owned()));
    }

    #[test]
    fn mutechat_and_unmutechat_mute_all_chat() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        let player = t.join("player");
        t.chat(admin, "/mutechat");
        t.take_messages(admin);
        t.chat(player, "hello");
        assert!(!t.take_chats(admin).contains(&"hello".to_owned()));
        t.chat(admin, "/unmutechat");
        t.chat(player, "hello again");
        assert!(t.take_chats(admin).contains(&"hello again".to_owned()));
    }

    #[test]
    fn reset_resets_the_game() {
        let mut game = MatchGame::start(MatchGame::quick_config(), 1, 1);
        game.score(game.red[0]);
        game.chat(game.admin(), "/reset");
        game.ticks(2);
        assert_eq!(game.scoreboard.period, 0);
        assert_eq!(game.scoreboard.red_score, 0);
        assert!(game.heard("Game reset by red0"), "{:?}", game.heard);
    }

    #[test]
    fn reset_works_in_every_game_mode() {
        let mut t = TestServer::new(PermanentWarmup::new(1, SpawnPoint::Center));
        let admin = t.join_admin("admin");
        t.take_messages(admin);
        t.tick();
        let start = |t: &mut TestServer<PermanentWarmup>| {
            t.ctx()
                .objects
                .pucks()
                .next()
                .unwrap()
                .1
                .body
                .pose
                .translation
        };
        let puck_start = start(&mut t);
        t.ctx()
            .objects
            .pucks_mut()
            .next()
            .unwrap()
            .1
            .body
            .pose
            .translation = Vec3::new(5.0, 1.0, 5.0);
        t.chat(admin, "/reset");
        // The new game puts the warmup puck back where it starts.
        let puck = start(&mut t);
        assert_eq!((puck.x, puck.z), (puck_start.x, puck_start.z));
        assert_eq!(t.take_chats(admin), ["Game reset by admin"]);
    }

    #[test]
    fn serverrestart_with_exit_asks_the_server_to_exit_for_a_restart() {
        let mut t = match_server();
        t.server.config.restart = RestartMethod::Exit;
        let admin = t.join_admin("admin");
        t.take_messages(admin);
        t.chat(admin, "/serverrestart");
        assert_eq!(t.server.exit_requested, Some(ServerExit::Restart));
        assert_eq!(t.take_chats(admin), ["admin started server restart"]);
    }

    #[test]
    fn serverrestart_says_when_restarts_are_unavailable() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        t.take_messages(admin);
        t.chat(admin, "/serverrestart");
        assert_eq!(t.server.exit_requested, None);
        assert_eq!(
            t.take_chats(admin),
            ["Restart is not available on this server"]
        );
    }

    #[test]
    fn serverrestart_needs_an_administrator() {
        let mut t = match_server();
        t.server.config.restart = RestartMethod::Exit;
        let player = t.join("player");
        t.chat(player, "/serverrestart");
        assert_eq!(t.server.exit_requested, None);
    }

    #[test]
    fn replay_turns_server_side_replays_on_and_off() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        t.take_messages(admin);
        t.chat(admin, "/replay on");
        assert_eq!(t.server.config.recording_enabled, ReplayRecording::On);
        t.chat(admin, "/replay off");
        assert_eq!(t.server.config.recording_enabled, ReplayRecording::Off);
        assert_eq!(
            t.take_chats(admin),
            ["Replays enabled by admin", "Replays disabled by admin"]
        );
    }

    /// Kicks with `/kickall pattern` from a server with MigoMipo and Other, and returns the patterns
    /// that did not kick exactly MigoMipo.
    fn kickall_failures(patterns: &[&'static str]) -> Vec<&'static str> {
        let mut failures = vec![];
        for &pattern in patterns {
            let mut t = match_server();
            let admin = t.join_admin("admin");
            let target = t.join("MigoMipo");
            let other = t.join("Other");
            t.chat(admin, &format!("/kickall {pattern}"));
            if t.ctx().players.get(target).is_some() || t.ctx().players.get(other).is_none() {
                failures.push(pattern);
            }
        }
        failures
    }

    #[test]
    fn kickall_kicks_players_with_the_exact_name() {
        assert_eq!(kickall_failures(&["MigoMipo"]), Vec::<&str>::new());
    }

    #[test]
    fn kickall_ignores_case_and_supports_wildcards() {
        let patterns = ["migomipo", "Migo%", "migo%", "%Mipo", "%mipo", "%gomi%"];
        let failures = kickall_failures(&patterns);
        assert!(
            failures.is_empty(),
            "patterns that did not kick only MigoMipo: {failures:?}"
        );
    }

    #[test]
    fn banall_kicks_and_bans_players_by_name() {
        let mut t = match_server();
        let admin = t.join_admin("admin");
        let target = t.join("MigoMipo");
        t.chat(admin, "/banall MigoMipo");
        assert!(t.ctx().players.get(target).is_none());
        assert!(t.try_join("again").is_none());
    }
}
