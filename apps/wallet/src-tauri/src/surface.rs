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

pub(crate) fn builder() -> Builder<Wry> {
    commands(Builder::new()).events(collect_events![
        crate::event::BalanceChanged,
        crate::event::TxsDetected,
        crate::event::TxUpdated,
        crate::event::TxConfirmed,
        crate::event::LoadingChainsChanged,
        crate::event::StaleChainsChanged,
        crate::event::LockChanged,
        crate::event::StartupChanged,
        crate::event::PricesChanged,
        crate::event::PriceHistoryChanged,
    ])
}
