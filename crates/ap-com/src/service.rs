//! The [`service!`](crate::service!) macro: typed proxies and skeletons from a service definition.
//!
//! It replaces the Java service generator of the C++ platform. A definition such as
//!
//! ```
//! ap_com::service! {
//!     /// Radar sensor service.
//!     pub mod radar {
//!         id = 0x1234, major = 1;
//!         methods {
//!             /// Applies a configuration; returns whether it was accepted.
//!             1 => fn calibrate(config: String) -> bool;
//!             /// Moves the antenna; returns success and the new position.
//!             2 => fn adjust(position: u32, velocity: u32) -> (bool, u32);
//!         }
//!         events {
//!             /// Emitted when the radar detects an obstacle closer than the brake distance.
//!             0x8001 => brake_event: u32;
//!         }
//!         fields {
//!             /// Detection range in metres (getter 0x10, setter 0x11, notifier 0x8010).
//!             0x10, 0x11, 0x8010 => range: u32;
//!         }
//!     }
//! }
//!
//! struct Radar { position: u32 }
//!
//! impl radar::Service for Radar {
//!     fn calibrate(&mut self, config: String) -> Result<bool, ap_com::message::ReturnCode> {
//!         Ok(!config.is_empty())
//!     }
//!     fn adjust(&mut self, position: u32, _velocity: u32) -> Result<(bool, u32), ap_com::message::ReturnCode> {
//!         self.position = position;
//!         Ok((true, self.position))
//!     }
//! }
//!
//! let skeleton = radar::Skeleton::offer_tcp("127.0.0.1:0", Radar { position: 0 }).unwrap();
//! let proxy = radar::Proxy::connect(skeleton.local_addr()).unwrap();
//! assert_eq!(proxy.adjust(90, 5).unwrap(), (true, 90));
//! assert!(proxy.calibrate("mode=long".into()).unwrap());
//!
//! let brakes = proxy.brake_event().unwrap();
//! skeleton.brake_event(&3).unwrap();
//! assert_eq!(brakes.recv_timeout(std::time::Duration::from_secs(1)).unwrap(), 3);
//!
//! skeleton.range().update(&150).unwrap();
//! assert_eq!(proxy.range().get().unwrap(), 150);
//! assert_eq!(proxy.range().set(&80).unwrap(), 80);
//! ```
//!
//! generates the module `radar` with a `Service` trait for the provider, a `Skeleton` that offers
//! it and sends its events, and a `Proxy` with one typed method per method and one subscription
//! function per event; each field gets a handle for get, set and subscribe on both sides
//! (`fields` is optional, and the field type must implement `Default`). Arguments are serialized as a tuple, so any type implementing
//! [`Serialize`](crate::wire::Serialize) and [`Deserialize`](crate::wire::Deserialize) can be used.

/// Generates a typed service interface. See the [module documentation](mod@crate::service).
#[macro_export]
macro_rules! service {
    (
        $(#[$meta:meta])*
        $vis:vis mod $name:ident {
            id = $sid:expr, major = $major:expr;
            methods {
                $(
                    $(#[$mmeta:meta])*
                    $mid:literal => fn $method:ident ( $($arg:ident : $aty:ty),* $(,)? ) -> $ret:ty;
                )*
            }
            events {
                $(
                    $(#[$emeta:meta])*
                    $eid:literal => $event:ident : $ety:ty;
                )*
            }
            $(
                fields {
                    $(
                        $(#[$fmeta:meta])*
                        $fget:literal, $fset:literal, $fnot:literal => $field:ident : $fty:ty;
                    )*
                }
            )?
        }
    ) => {
        $(#[$meta])*
        #[allow(dead_code, unreachable_pub)] // generated API; callers may use only part of it
        $vis mod $name {
            #[allow(unused_imports)]
            use super::*;

            /// Service id.
            pub const SERVICE_ID: u16 = $sid;
            /// Major interface version.
            pub const MAJOR_VERSION: u8 = $major;

            /// Implemented by the provider of the service.
            pub trait Service: Send + 'static {
                $(
                    $(#[$mmeta])*
                    fn $method(&mut self, $($arg: $aty),*)
                        -> ::core::result::Result<$ret, $crate::message::ReturnCode>;
                )*
            }

            struct Dispatch<S>(S);

            impl<S: Service> $crate::transport::MethodHandler for Dispatch<S> {
                fn handle(
                    &mut self,
                    method_id: u16,
                    payload: &[u8],
                ) -> ::core::result::Result<::std::vec::Vec<u8>, $crate::message::ReturnCode> {
                    match method_id {
                        $(
                            $mid => {
                                let ($($arg,)*): ($($aty,)*) = $crate::wire::from_bytes(payload)
                                    .map_err(|_| $crate::message::ReturnCode::MalformedMessage)?;
                                let out = self.0.$method($($arg),*)?;
                                $crate::wire::to_bytes(&out)
                                    .map_err(|_| $crate::message::ReturnCode::NotOk)
                            }
                        )*
                        _ => Err($crate::message::ReturnCode::UnknownMethod),
                    }
                }
            }

            /// Offers the service and sends its events.
            #[derive(Debug)]
            pub struct Skeleton {
                server: $crate::transport::ServiceServer,
            }

            impl Skeleton {
                /// Offers `service` on a TCP address.
                pub fn offer_tcp(
                    addr: impl ::std::net::ToSocketAddrs,
                    service: impl Service,
                ) -> ::core::result::Result<Self, $crate::ComError> {
                    Self::with_fields($crate::transport::ServiceServer::bind_tcp(
                        addr, SERVICE_ID, MAJOR_VERSION, Dispatch(service))?)
                }

                /// Offers `service` on a Unix domain socket.
                pub fn offer_unix(
                    path: impl ::core::convert::AsRef<::std::path::Path>,
                    service: impl Service,
                ) -> ::core::result::Result<Self, $crate::ComError> {
                    Self::with_fields($crate::transport::ServiceServer::bind_unix(
                        path, SERVICE_ID, MAJOR_VERSION, Dispatch(service))?)
                }

                fn with_fields(
                    server: $crate::transport::ServiceServer,
                ) -> ::core::result::Result<Self, $crate::ComError> {
                    $( $( server.register_field::<$fty>($fget, $fset, $fnot)?; )* )?
                    Ok(Self { server })
                }

                /// Also offers the service over UDP; returns the bound address.
                pub fn offer_udp(
                    &self,
                    addr: impl ::std::net::ToSocketAddrs,
                ) -> ::core::result::Result<::std::net::SocketAddr, $crate::ComError> {
                    self.server.add_udp(addr)
                }

                /// Where the service is offered.
                #[must_use]
                pub fn local_addr(&self) -> &$crate::transport::LocalAddr {
                    self.server.local_addr()
                }

                $( $(
                    $(#[$fmeta])*
                    ///
                    /// The provider's handle of this field: read it or update it (which notifies).
                    pub fn $field(&self) -> $crate::transport::FieldSkeleton<'_, $fty> {
                        $crate::transport::FieldSkeleton::new(&self.server, $fget)
                    }
                )* )?

                /// The underlying server.
                #[must_use]
                pub fn server(&self) -> &$crate::transport::ServiceServer {
                    &self.server
                }

                $(
                    $(#[$emeta])*
                    ///
                    /// Sends the event to all subscribers and returns how many received it.
                    pub fn $event(&self, value: &$ety) -> ::core::result::Result<usize, $crate::ComError> {
                        let payload = $crate::wire::to_bytes(value)?;
                        self.server.notify($eid, &payload)
                    }
                )*
            }

            /// Uses the service.
            #[derive(Debug)]
            pub struct Proxy {
                client: $crate::transport::ServiceClient,
                timeout: ::std::time::Duration,
            }

            impl Proxy {
                /// Connects to a skeleton.
                pub fn connect(
                    addr: &$crate::transport::LocalAddr,
                ) -> ::core::result::Result<Self, $crate::ComError> {
                    let client = $crate::transport::ServiceClient::connect(addr, SERVICE_ID, MAJOR_VERSION)?;
                    Ok(Self { client, timeout: ::std::time::Duration::from_secs(5) })
                }

                $( $(
                    $(#[$fmeta])*
                    ///
                    /// Get, set or subscribe to this field.
                    pub fn $field(&self) -> $crate::transport::FieldProxy<'_, $fty> {
                        $crate::transport::FieldProxy::new(&self.client, $fget, $fset, $fnot, self.timeout)
                    }
                )* )?

                /// Sets how long calls wait for a response (default 5 s).
                pub fn set_timeout(&mut self, timeout: ::std::time::Duration) {
                    self.timeout = timeout;
                }

                $(
                    $(#[$mmeta])*
                    pub fn $method(&self, $($arg: $aty),*) -> ::core::result::Result<$ret, $crate::ComError> {
                        let payload = $crate::wire::to_bytes(&($($arg,)*))?;
                        let response = self.client.call($mid, &payload, self.timeout)?;
                        $crate::wire::from_bytes(&response)
                    }
                )*

                $(
                    $(#[$emeta])*
                    ///
                    /// Subscribes to the event.
                    pub fn $event(
                        &self,
                    ) -> ::core::result::Result<$crate::transport::EventReceiver<$ety>, $crate::ComError> {
                        self.client.subscribe($eid, self.timeout).map($crate::transport::EventReceiver::new)
                    }
                )*
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::ComError;
    use crate::message::ReturnCode;

    crate::service! {
        /// Test service.
        pub mod counter {
            id = 0x4242, major = 2;
            methods {
                /// Adds and returns the total.
                1 => fn add(amount: i64) -> i64;
                /// Resets the counter.
                2 => fn reset() -> ();
                /// Fails on purpose.
                3 => fn fail(code: u8) -> bool;
            }
            events {
                /// The total after every change.
                0x8001 => total: i64;
            }
            fields {
                /// A label clients may change.
                0x20, 0x21, 0x8020 => label: String;
            }
        }
    }

    struct Counter(i64);

    impl counter::Service for Counter {
        fn add(&mut self, amount: i64) -> Result<i64, ReturnCode> {
            self.0 = self.0.checked_add(amount).ok_or(ReturnCode::NotOk)?;
            Ok(self.0)
        }
        fn reset(&mut self) -> Result<(), ReturnCode> {
            self.0 = 0;
            Ok(())
        }
        fn fail(&mut self, code: u8) -> Result<bool, ReturnCode> {
            Err(ReturnCode::Other(code))
        }
    }

    #[test]
    fn generated_proxy_and_skeleton_talk() {
        let skeleton = counter::Skeleton::offer_tcp("127.0.0.1:0", Counter(0)).unwrap();
        let proxy = counter::Proxy::connect(skeleton.local_addr()).unwrap();
        assert_eq!(proxy.add(5).unwrap(), 5);
        assert_eq!(proxy.add(-2).unwrap(), 3);
        proxy.reset().unwrap();
        assert_eq!(proxy.add(1).unwrap(), 1);
        assert_eq!(
            proxy.add(i64::MAX),
            Err(ComError::Remote(ReturnCode::NotOk))
        );
        assert_eq!(
            proxy.fail(0x42),
            Err(ComError::Remote(ReturnCode::Other(0x42)))
        );

        let totals = proxy.total().unwrap();
        assert_eq!(skeleton.total(&7).unwrap(), 1);
        assert_eq!(totals.recv_timeout(Duration::from_secs(1)).unwrap(), 7);
        assert_eq!(counter::SERVICE_ID, 0x4242);

        skeleton.label().update(&"lane".to_owned()).unwrap();
        let udp = skeleton.offer_udp("127.0.0.1:0").unwrap();
        let over_udp = counter::Proxy::connect(&crate::transport::LocalAddr::Udp(udp)).unwrap();
        assert_eq!(over_udp.label().get().unwrap(), "lane");
        assert_eq!(over_udp.label().set(&"exit".into()).unwrap(), "exit");
        assert_eq!(skeleton.label().get().unwrap(), "exit");
        assert_eq!(over_udp.add(3).unwrap(), 4);
    }
}
