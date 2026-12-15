//! The health management daemon as a SOME/IP service, for consoles and tools.

ap_com::service! {
    /// Health of the processes supervised by `ap-phm`.
    pub mod phm_service {
        id = 0x0520, major = 1;
        methods {
            /// Status of every supervised entity as JSON:
            /// `[{"entity", "active", "supervisions": [{"name", "status"}]}]`.
            1 => fn status() -> String;
        }
        events {
            /// An expired supervision and what state management did about it.
            0x8001 => expired: String;
        }
    }
}
