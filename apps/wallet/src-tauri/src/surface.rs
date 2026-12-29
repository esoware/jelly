use tauri::Wry;
use tauri_specta::{Builder, ErrorHandlingMode, collect_commands, collect_events};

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

pub(crate) fn builder() -> Builder<Wry> {
    commands(Builder::new())
        .error_handling(ErrorHandlingMode::Result)
        .events(collect_events![
            crate::event::BalanceChanged,
            crate::event::TxDetected,
            crate::event::TxUpdated,
            crate::event::TxConfirmed,
            crate::event::LoadingChainsChanged,
            crate::event::StaleChainsChanged,
            crate::event::LockChanged,
            crate::event::StartupChanged,
            crate::event::PricesChanged,
            crate::event::PriceHistoryChanged,
        ])
        // Every type has one shape in both directions.
        .disable_serde_phases()
        // `Amount` and `Price` cross as decimal strings that the frontend parses as bigint,
        // so every other IPC integer must stay below 2^53.
        .dangerously_cast_bigints_to_number()
}
