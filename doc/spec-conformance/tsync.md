# ara::tsync - conformance to AUTOSAR AP R25-11 (SWS_TimeSynchronization)

> **Written against the C++ implementation.** This audit was done on the C++ code, which `master` no
> longer contains. File and type names below refer to the last C++ version,
> [commit 338d6795](https://github.com/ahmed192a/Adaptive-Platform/tree/338d6795). The Rust crate
> `ap-tsync` has not been re-audited yet; its status is in [rust-rewrite.md](../rust-rewrite.md).

Source: *AUTOSAR_AP_SWS_TimeSynchronization.pdf*, R25-11 (prefix `SWS_TS_`).
**Important limitation:** the retrievable R25-11 text contains the functional specification and
the class/method *names*, but not the section 8 API tables. Signatures, callback types and numeric
error values below come from the R23-11 text where it was readable (marked R23-11) and are
otherwise **Unverified**. Nothing is invented.
Status values: Implemented, Partial, Missing, Deviation, Unverified.

## Layering

* `TimeBaseResource` / `TimeBaseProvider` (`time_base.h`) - the time base engine (clock extrapolation,
  slew/step, timeout). Not part of the SWS.
* `SynchronizedTimeBaseConsumer`, `SynchronizedTimeBaseProvider`, `SynchronizedTimeBaseStatus`
  (`synchronized_time_base.h`) - the SWS API. Bound to a time base by `InstanceSpecifier` through
  `TimeBaseRegistry::Bind`. Unbound -> `kDaemonConnectionLost` / neutral values.

## Types

| Requirement / API | Status | Notes |
|---|---|---|
| `SynchronizationStatus` (SWS_TS_01050, R23-11): `kNotSynchronizedUntilStartup=0, kTimeOut=1, kSynchronized=2, kSynchToGateway=3` | Implemented | **Fixed.** The engine used bit-mask flags (`SYNCHRONIZED=1, TIMEOUT=2, SYNC_TO_GATEWAY=4`); they remain internal (`StatusFlags`) and are mapped by `ToSynchronizationStatus()`. |
| `LeapJump` (SWS_TS_01051, R23-11): `kTimeLeapNone=0, kTimeLeapFuture=1, kTimeLeapPast=2` | Implemented | **Fixed.** Previously only a TIME_LEAP flag without direction. |
| Initial status `kNotSynchronizedUntilStartup` (SWS_TS_00032), initial leap none (00064) | Implemented | |
| `Timestamp` (8.9) | Deviation / Unverified | `std::chrono` time point (ns). The SWS struct layout is not retrievable. |
| `TimeBase` struct (8.9), `TimePrecisionMeasurement` | Partial | `TimePrecisionMeasurement` and `TimeValidationData` structs exist with glb time, status, rate deviation and path delay (clamped to uint32); exact SWS field names/types **Unverified** (section 8.9 not retrievable in R25-11 or R22-11). |
| `UserData` | Deviation | Max 3 bytes, passed as pointer+length / returned as `std::vector<uint8_t>` (the SWS uses `ara::core::Span<const Byte>`, which does not compile under `-Werror` here). `kMaxUserDataSize` value Unverified. |

## SynchronizedTimeBaseStatus (SWS 8.6.2)

| Member | Status | Notes |
|---|---|---|
| `GetSynchronizationStatus` | Implemented | |
| `GetLeapJump` | Implemented | |
| `GetUserData` | Implemented | Empty when none (SWS_TS_00120). |
| `GetCreationTime`, `GetCreationLocalTime` | Implemented | Return types Unverified. |
| `GetRateCorrected`, `GetRateExceeded` | Implemented | SWS_TS_14224 (RATE_CORRECTED sticky once a rate is calculated), SWS_TS_14228 (RATE_EXCEEDED when abs(rate) > `rateCorrectionThreshold`, 0 disables). Verified in R22-11 and R25-11. Tests `RateCorrected*`, `RateExceeded*`. |

## SynchronizedTimeBaseConsumer (SWS 8.4.2)

| Member | Status | Notes |
|---|---|---|
| ctor(`InstanceSpecifier`), move-only | Implemented | Signature Unverified. |
| `GetTimeWithStatus` (SWS_TS_14218, 00127) | Implemented | Returns `SynchronizedTimeBaseStatus` (per Figure 5.1 / 00127; 14218 text says "GetSynchronizationStatus object" - a spec inconsistency). |
| `GetRateDeviation` (SWS_TS_00202, 00053, 00070) | Implemented | `0.0` if none calculated (00070). |
| `RegisterStatusChangeNotifier` (00701) | Implemented | Callback and return type Unverified (here `Result<void>`, `kDaemonConnectionLost` if unbound). |
| `RegisterSynchronizationStateChangeNotifier` (00702) | Implemented | Same; callback gets the new `SynchronizationStatus`. |
| `RegisterTimeLeapNotifier` (00703) | Implemented | Callback gets the `LeapJump`. |
| `Unregister*Notifier` x3 | Implemented | |
| `RegisterTimePrecisionMeasurementNotifier` (00800) and its Unregister | Implemented | Rejected with `kFunctionNotSupported` on a system-wide-global-time-master base (00803); offset bases fill only glb time and status (00801). Verified R25-11/R22-11 text; callback type Unverified. |
| `RegisterTimeValidationNotification` / validation notification classes (00424-00427) | Implemented | Consumer-side (01016). One notifier per consumer; delivers master timing data and Pdelay responder data (`TimeValidationData::Kind`). Layout of the SWS data Unverified. |

## SynchronizedTimeBaseProvider (SWS 8.5.1, SWS_TS_01100-01115, R23-11)

| Member | Status | Notes |
|---|---|---|
| ctor(`InstanceSpecifier`), move-only, dtor | Implemented | |
| `SetTime(Timestamp, userData)` | Implemented | Steps the time unconditionally. `Span` parameter replaced by pointer+length. |
| `UpdateTime(Timestamp, userData)` | Implemented | Slews small offsets, steps large ones (`stepThreshold`). |
| `GetCurrentTime()` | Implemented | |
| `SetRateCorrection(double)` (00061-00063, 14225) | Implemented | `kFunctionNotSupported` unless `TimeBaseConfig::allowProviderRateCorrection` (00061); `kLimitsExceeded` beyond `providerRateDeviationMax` (00063; the spec also calls it `MasterRateDeviationMax` in 00061 - inconsistency). The time base runs at `1+correction`. |
| `GetRateDeviation()` | Implemented | |
| `SetUserData`, `GetUserData` | Implemented | |
| `OffsetTimeBaseProvider` (`SetOffsetTime`, SWS_TS_012xx) | Implemented | Ids 01201-01214 (R22-11/R25-11): `SetOffsetTime` (`kTimeCannotSet` 01107/01207 on a non-offset base), `GetCurrentTime`, `SetRateCorrection`, `GetRateDeviation`, `SetUserData`/`GetUserData`, validation register/unregister, `SetMasterTimingData`, `SetPdelayResponderData`. Config `isOffsetTimeBase`. |
| `RegisterTimeValidationNotification` / `Unregister...` (provider, 01114/01115) | Implemented | A new registration overwrites the previous notifier. |

## Error domain

| Item | Status | Notes |
|---|---|---|
| `TsyncErrorDomain`, `GetTsyncErrorDomain`/`MakeErrorCode` (8.10) | Partial | Implemented as `TsyncErrorDomain`, `GetTsyncDomain()`, `MakeErrorCode`. The function name differs from the SWS (`GetTsyncErrorDomain` vs `GetTsyncDomain`) - Deviation, kept for consistency with the other clusters. |
| Codes `kDaemonConnectionLost`, `kFunctionNotSupported`, `kLimitsExceeded` | Implemented | Names from the SWS; **numeric values Unverified** (5, 6, 7 here). |
| Codes `kNotSynchronized`, `kInvalidArgument`, `kAlreadyExists`, `kNotFound` | Deviation | Implementation extensions of the engine API. |
| Domain id | **Unverified -> resolved as distinct** | The old id `0x8000000000000501` was identical to ara::nm's. tsync now uses `0x8000000000000502`; the normative id cannot be obtained from the retrievable text (SWS_CORE_90023 not available). |

## Functional behaviour

| Requirement | Status | Notes |
|---|---|---|
| Timeout detection -> `kTimeOut` | Implemented | |
| Gateway synchronization -> `kSynchToGateway` | Implemented | |
| Time leap detection and direction (SWS_TS_00027) | Implemented | Leap if an update differs by more than `stepThreshold`. |
| Time base as a continuous synchronized time with rate deviation | Implemented | |
| Security events (7.4.1), diagnostics, StbM-to-AP mapping (Table 7.1) | **Missing** | |
| `GetCurrentTime` on the consumer (Table 7.1 maps AP `GetTimeWithStatus` to `StbM_GetCurrentTime`) | n/a | Consumer exposes `GetTimeWithStatus` only, as in the SWS. |

## Gap-closing pass

New: `TsyncErrc::kTimeCannotSet = 8` (the numeric value is **Unverified**; the name and requirement ids
01107/01207 come from R22-11/R25-11). The error-domain id remains `0x8000000000000502`, an
implementation choice, because the normative id is not retrievable. Still open: security events,
diagnostics and the StbM mapping (rows above). Where R25-11 text was unavailable, R22-11 was used; the
two releases agree on the cited requirements.
Demo: `App/demo/time_sync_clock` (provider/consumer, slew vs step, rate flags, timeout).
