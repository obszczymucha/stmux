use std::collections::HashMap;
use std::io::Write;
use std::{
    cmp::{max, min},
    fs::{File, remove_file},
    path::Path,
    process::Command,
    thread,
};

use crate::model::{SessionName, TmuxSession, TmuxSessions, WindowDimension};
use crate::sessions::SessionStorage;
use crate::tmux::{self, Tmux};
use crate::window::{Window, WindowImpl};

const FZF_DEFAULT_OPTS: &str = "--bind=alt-q:close,alt-j:down,alt-k:up,alt-u:page-up,alt-d:page-down,tab:accept --color=fg:#cdd6f4,header:#f38ba8,info:#cba6f7,pointer:#f5e0dc --color=marker:#b4befe,fg+:#cdd6f4,prompt:#cba6f7,hl+:#f38ba8 --color=selected-bg:#45475a";

pub(crate) trait Session {
    fn find(&self, session_names: Vec<SessionName>, title: Option<String>);
    fn select(&self, name: &str, sessions: &dyn SessionStorage);
    fn save(&self, sessions: &dyn SessionStorage);
    fn delete(&self, session_name: &str, sessions: &dyn SessionStorage);
    fn update(&self, session_name: &str, session: TmuxSession, sessions: &dyn SessionStorage);
    fn list(&self) -> TmuxSessions;
    fn list_names(&self) -> Vec<SessionName>;
    fn list_other_session_names(&self) -> Vec<SessionName>;
}

pub(crate) struct SessionImpl<'t, T: Tmux> {
    tmux: &'t T,
}

impl<'t, T: Tmux> SessionImpl<'t, T> {
    pub(crate) fn new(tmux: &'t T) -> Self {
        Self { tmux }
    }
}

/// Whether the popup would overflow the window with its list below the input, but fits with it above.
/// The input is the second row from the popup's edge, inside the border.
fn should_list_above(cursor_y: usize, height: usize, window_height: usize) -> bool {
    let fits_below = cursor_y + height <= window_height + 1;
    let fits_above = cursor_y + 2 >= height;
    !fits_below && fits_above
}

impl<'t, T: Tmux> Session for SessionImpl<'t, T> {
    fn find(&self, session_names: Vec<SessionName>, title: Option<String>) {
        let window_dimension = self.tmux.window_dimension();
        let input_fifo_path = "/tmp/stmux_fzf_input.fifo";
        let popup_title = title.map(|t| format!(" {} ", t));
        let title_len = popup_title.as_ref().map_or(0, |t| t.len() + 4);
        let width = session_names
            .iter()
            .map(|item| item.len())
            .max()
            .unwrap_or(title_len)
            + 6;
        let max_height = 5;
        let mut popup_width = max(width, title_len);

        if session_names.len() > max_height && width >= title_len {
            popup_width += 1;
        }

        let height = min(session_names.len(), max_height) + 4;

        if !Path::new(input_fifo_path).exists() {
            let _ = nix::unistd::mkfifo(input_fifo_path, nix::sys::stat::Mode::S_IRWXU);
        }

        let write_thread = thread::spawn(move || -> Result<(), std::io::Error> {
            let mut fifo = File::create(input_fifo_path).unwrap();

            for item in session_names.into_iter() {
                let _ = writeln!(fifo, "{}", item);
            }

            Ok(())
        });

        // TODO: Extract into fzf-popup module.
        let cursor_color = "#a08afa";
        let colors_table = [
            "--color=border:#806aba",
            "--color=scrollbar:#5c5068",
            "--color=separator:#5c5068",
            "--color=label:italic:#9f7fff",
            "--color=gutter:#1a1323",
            "--color=current-bg:#3a2943",
            "--color=marker:#FF0000",
        ];

        let colors = colors_table.join(" ");

        // Position the input on the cursor line, or centre-ish if unavailable. y is the bottom edge.
        let cursor = self.tmux.get_cursor_position();
        let list_above = match (&cursor, &window_dimension) {
            (Some(cursor), Some(window)) => {
                should_list_above(max(cursor.y, 0) as usize, height, window.height)
            }
            _ => false,
        };
        let (x, bottom) = match cursor {
            Some(cursor) => (
                Some(max(cursor.x - 4, 0) as usize),
                Some(if list_above {
                    // On the last line only the bottom border falls off screen.
                    max(cursor.y, 0) as usize + 2
                } else {
                    max(cursor.y + height as i32 - 1, 0) as usize
                }),
            ),
            None => (
                None,
                window_dimension.as_ref().map(|d| (d.height / 2).saturating_sub(1)),
            ),
        };
        let (x, y) = tmux::floating_pane_position(
            window_dimension,
            &WindowDimension {
                width: popup_width,
                height,
            },
            x,
            bottom,
        );

        let border_label = if let Some(title) = popup_title {
            format!(" --border-label \"{}\" ", title)
        } else {
            "".to_string()
        };

        let split_left_key = "alt-h";
        let split_left_alt_key = "left";
        let split_right_key = "alt-l";
        let split_right_alt_key = "right";
        // The label goes on the border next to the list, away from the input.
        let (layout, label_pos) = if list_above {
            ("default", "top")
        } else {
            ("reverse", "bottom")
        };
        let fzf_opts = format!(
            "--no-multi --layout={} --border --border-label-pos {}{} {} --expect={} --expect={} --expect={} --expect={}",
            layout,
            label_pos,
            border_label,
            colors,
            split_left_key,
            split_left_alt_key,
            split_right_key,
            split_right_alt_key
        );

        // FIXME: Bundling the logic here is no good, we should pass what we want to do on select instead.
        let fzf_command = format!(
            r#"echo -ne "\\e]12;{}\\a"; cat {} | fzf {} | {{
                read -r key; read -r selection

                if [[ "$key" == "{}" || "$key" == "{}" ]]; then
                    stmux window smart-split left "$selection"
                elif [[ "$key" == "{}" || "$key" == "{}" ]]; then
                    stmux window smart-split right "$selection"
                else
                    stmux session select "$selection"
                fi
            }}"#,
            cursor_color,
            input_fifo_path,
            fzf_opts,
            split_left_key,
            split_left_alt_key,
            split_right_key,
            split_right_alt_key
        );

        let tmux_command = format!(
            "tmux new-pane -O -K -W -B none -e 'FZF_DEFAULT_OPTS={}' -x {} -y {} -X {} -Y {} '{}'",
            std::env::var("FZF_DEFAULT_OPTS").unwrap_or(FZF_DEFAULT_OPTS.to_string()),
            popup_width,
            height,
            x,
            y,
            fzf_command
        );

        let _ = Command::new("sh").arg("-c").arg(&tmux_command).output();

        let _ = write_thread.join().expect("Failed to join write thread");
        let _ = remove_file(input_fifo_path);
    }

    fn select(&self, name: &str, sessions: &dyn SessionStorage) {
        if !self.tmux.has_session(name) {
            if let Some(background) = sessions.restore(name)
                && !background
            {
                self.tmux.select_session(name);
            }
        } else {
            self.tmux.select_session(name);
        }
    }

    fn save(&self, _: &dyn SessionStorage) {
        unimplemented!()
    }

    fn delete(&self, session_name: &str, sessions: &dyn SessionStorage) {
        let mut stored_sessions = sessions.load();
        stored_sessions.remove(session_name);
        sessions.save(stored_sessions);
    }

    fn update(&self, session_name: &str, session: TmuxSession, sessions: &dyn SessionStorage) {
        let mut stored_sessions = sessions.load();
        stored_sessions.insert(session_name.to_string(), session);
        sessions.save(stored_sessions);
    }

    fn list(&self) -> TmuxSessions {
        let session_names = self.list_names();
        let mut sessions = HashMap::new();
        let window = WindowImpl::new(self.tmux);

        for name in session_names {
            let windows = window.list_with_pane_details(name.as_str());
            let session = TmuxSession {
                background: None,
                no_recent_tracking: None,
                windows,
                options: vec![],
            };

            sessions.insert(name.to_string(), session);
        }

        sessions
    }

    fn list_names(&self) -> Vec<SessionName> {
        self.tmux
            .list_sessions("#{session_name}")
            .unwrap_or_default()
    }

    fn list_other_session_names(&self) -> Vec<SessionName> {
        let current_session_name = self.tmux.current_session_name();
        self.list_names()
            .into_iter()
            .filter(|s| s != &current_session_name)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::should_list_above;

    #[test]
    fn lists_above_only_when_below_does_not_fit() {
        // Popup of 9 rows in a 40-row window (rows 0-39), top border one row above the cursor.
        assert!(!should_list_above(10, 9, 40));
        assert!(!should_list_above(32, 9, 40)); // rows 31-39
        assert!(should_list_above(33, 9, 40));
        assert!(should_list_above(39, 9, 40));
        // Fits neither way: keep the default.
        assert!(!should_list_above(4, 9, 6));
    }
}
