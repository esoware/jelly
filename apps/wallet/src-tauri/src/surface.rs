use tauri::Wry;
use tauri_specta::{Builder, collect_commands, collect_events};

macro_rules! jelly_commands {
    ( $( $area:ident : [ $( $name:ident ),+ $(,)? ] ),+ $(,)? ) => {
        #[cfg(feature = "test-util")]
        pub const COMMAND_NAMES: &[&str] = &[ $( $( stringify!($name) ),+ ),+ ];

        fn commands(builder: Builder<Wry>) -> Builder<Wry> {
            builder.commands(collect_commands![
                $( $( crate::command::$area::$name ),+ ),+
            ])
        }
    };
}

include!("../commands.rs");

macro_rules! jelly_events {
    ( $( $name:ident ),+ $(,)? ) => {
        #[cfg(feature = "test-util")]
        pub const EVENT_NAMES: &[&str] =
            &[ $( <crate::event::$name as tauri_specta::Event>::NAME ),+ ];

        fn events(builder: Builder<Wry>) -> Builder<Wry> {
            builder.events(collect_events![
                $( crate::event::$name ),+
            ])
        }
    };
}

jelly_events! {
    BalanceChanged,
    TxDetected,
    TxUpdated,
    TxConfirmed,
    LoadingChainsChanged,
    LockChanged,
    StartupChanged,
    PricesChanged,
    PriceHistoryChanged,
}

pub(crate) fn builder() -> Builder<Wry> {
    events(commands(Builder::new()))
        // Every type has one shape in both directions.
        .disable_serde_phases()
        // `Amount` and `Price` cross as decimal strings that the frontend parses as bigint,
        // so every other IPC integer must stay below 2^53.
        .dangerously_cast_bigints_to_number()
}
