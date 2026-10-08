//! `tear-types` — pure typed domain for the tear multiplexer.
//!
//! Owns the typed primitives ([`TearSession`], [`TearWindow`],
//! [`TearPane`], [`LayoutNode`], [`KeyTable`], [`StatusBar`],
//! [`TearTheme`]) plus the [`MultiplexerControl`] trait that every
//! backend (in-process, local daemon, remote SSH, tmux passthrough)
//! implements.
//!
//! **No subprocess. No filesystem.** Types + serde, the frame codec
//! over any `Read`/`Write`, and — on unix only — the socket profile
//! every tear socket is opened through ([`wire::socket`]).
//!
//! ## Why this crate exists at all
//!
//! `mado` (the pleme-io GPU terminal emulator) and `tear` (this
//! multiplexer) both need to model panes, windows, sessions, splits,
//! key tables, and status bars. Without a shared typed surface the
//! two apps would each grow their own duplicated `Pane` /
//! `WindowState` types — typical fleet drift. Putting the canonical
//! types here lets:
//!
//! 1. `mado` consume the same [`PaneId`] / [`WindowId`] it would
//!    receive from a remote `tear-daemon`, so tier-2 (mado driving a
//!    remote tear) and tier-3 (mado embedding `tear-core` in-process)
//!    speak the same vocabulary.
//! 2. Third-party drivers (a TUI status bar, a Slack notifier, a JIT
//!    pane-snapshot exporter) can implement [`MultiplexerControl`]
//!    against this crate alone — no runtime dep, no GPU surface, no
//!    tmux dep.
//! 3. The compounding directive's "solve once" rule applies — the
//!    next consumer (a hypothetical `gunma` shell-replay tool, a
//!    fleet pane-monitor) gets these types for free.
//!
//! ## What lives here vs. elsewhere
//!
//! Pure data, the trait surface and the wire. Anything that opens a PTY
//! or talks to disk lives in `tear-core`. The RPC itself — serving it and
//! calling it — lives in `tear-daemon` / `tear-client`; both open their
//! sockets through [`wire::socket`], so a socket's buffers and its Nagle
//! setting are decided in one place (PERFORMANCE.md R8).

#![forbid(unsafe_code)]
#![doc(html_root_url = "https://docs.rs/tear-types/0.1.0")]

pub mod address;
pub mod block;
pub mod byte_string;
pub mod capability;
pub mod cast;
pub mod control;
pub mod direction;
#[cfg(feature = "engate")]
pub mod engate_wrap;
pub mod freio;
pub mod genesis;
pub mod geometry;
pub mod graphics;
pub mod host_role;
pub mod id;
pub mod keybind;
pub mod layout;
pub mod live;
pub mod modes;
pub mod pane;
pub mod pane_snapshot;
pub mod path;
pub mod plan;
#[cfg(feature = "bench-probes")]
pub mod probes;
pub mod probe_env {
    pub const FAULTS: &str = "TEAR_BENCH_FAULTS";
    pub const DUMP: &str = "TEAR_BENCH_PROBES_DIR";
}
pub mod session;
pub mod shutai;
pub mod spawn_env;
pub mod statusbar;
pub mod theme;
pub mod waking;
pub mod window;
pub mod wire;
pub mod yurai;

#[macro_export]
macro_rules! closed_vocabulary {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $($name::$variant => $wire),+
                }
            }

            #[must_use]
            pub fn parse(s: &str) -> Option<Self> {
                match s {
                    $($wire => Some($name::$variant),)+
                    _ => None,
                }
            }

            #[must_use]
            pub const fn index(self) -> usize {
                self as usize
            }
        }
    };
}

#[macro_export]
macro_rules! probe {
    ($counter:ident) => {
        $crate::probe!($counter, 1)
    };
    ($counter:ident, $n:expr) => {
        #[cfg(feature = "bench-probes")]
        $crate::probes::bump($crate::probes::Counter::$counter, ($n) as u64);
    };
}

#[macro_export]
macro_rules! probe_gauge {
    (raise $gauge:ident, $n:expr) => {
        #[cfg(feature = "bench-probes")]
        $crate::probes::raise($crate::probes::Gauge::$gauge, ($n) as u64);
    };
    (lower $gauge:ident, $n:expr) => {
        #[cfg(feature = "bench-probes")]
        $crate::probes::lower($crate::probes::Gauge::$gauge, ($n) as u64);
    };
}

// `address::Segment` is deliberately NOT re-exported: the crate root
// already binds `Segment` to the status-bar widget. Reach the address
// label as `tear_types::address::Segment`.
pub use address::{Address, AddressError, Pattern, PatternError, PatternToken, SegmentError};
pub use block::Block;
pub use capability::{Capability, DaemonHello, DaemonIdentity};
pub use cast::{CastParseError, CastRow, CastRowKind};
pub use control::{
    BRACKETED_PASTE_CLOSE, BRACKETED_PASTE_OPEN, ControlError, ControlResult, MultiplexerControl,
};
pub use direction::{Direction, SplitOrientation};
pub use freio::{Admission, Freio, RefusalReason};
pub use genesis::{Genesis, Guid};
pub use geometry::Rect;
pub use graphics::{GRAPHIC_PAYLOAD_MAX, Graphic, GraphicProtocol};
pub use host_role::{HostRole, TearCaps};
pub use id::{DefinitionId, InstanceId, PaneId, SessionId, WindowId};
pub use keybind::{Action, KeyBind, KeyChord, KeyTable, KeyTableName};
pub use layout::{LayoutError, LayoutKind, LayoutNode, LeafRemoval, MIN_RATIO, Size};
pub use live::{Durability, LiveSession};
pub use modes::{ModeSet, MouseTracking};
pub use pane::{InputPolicy, PaneState, PaneStats, TearPane};
pub use pane_snapshot::{
    ANSI_BRIGHT_COLORS, ANSI_COLORS, Cell, CellAttrs, Color, PaneSnapshot, ansi_256_color,
    default_ansi_palette,
};
pub use plan::{LayoutPlan, PaneSlot, PlanError, SpawnSpec, WindowPlan};
pub use session::{SessionSource, SessionState, TearSession};
pub use shutai::{Attested, Declared, Shutai};
pub use spawn_env::SpawnEnv;
pub use statusbar::{Segment, SegmentAlignment, SignalRenderMode, StatusBar, TearSignalKind};
pub use theme::HexColor;
pub use theme::TearTheme;
pub use window::{TearWindow, WindowState};
pub use yurai::Yurai;
