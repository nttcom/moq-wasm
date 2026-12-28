// Type aliases for the generated UniFFI types, in the package apps import from.
// The FFI types stay the public API; these only shorten imports.

package com.nttcom.moqwasm

typealias AudioDelivery = com.nttcom.moqwasm.ffi.AudioDelivery
typealias BitratePreference = com.nttcom.moqwasm.ffi.BitratePreference
typealias BroadcastBuilder = com.nttcom.moqwasm.ffi.BroadcastBuilder
typealias BroadcastEvent = com.nttcom.moqwasm.ffi.BroadcastEvent
typealias BroadcastWatch = com.nttcom.moqwasm.ffi.BroadcastWatch
typealias Catalog = com.nttcom.moqwasm.ffi.Catalog
typealias CatalogStream = com.nttcom.moqwasm.ffi.CatalogStream
typealias CatalogTrack = com.nttcom.moqwasm.ffi.CatalogTrack
typealias CertificateVerification = com.nttcom.moqwasm.ffi.CertificateVerification
typealias ConnectOptions = com.nttcom.moqwasm.ffi.ConnectOptions
typealias Demand = com.nttcom.moqwasm.ffi.Demand
typealias EventTimeline = com.nttcom.moqwasm.ffi.EventTimeline
typealias EventTimelineOptions = com.nttcom.moqwasm.ffi.EventTimelineOptions
typealias FollowOptions = com.nttcom.moqwasm.ffi.FollowOptions
typealias FollowedTrack = com.nttcom.moqwasm.ffi.FollowedTrack
typealias LocalBroadcast = com.nttcom.moqwasm.ffi.LocalBroadcast
typealias Location = com.nttcom.moqwasm.ffi.Location
typealias LogLevel = com.nttcom.moqwasm.ffi.LogLevel
typealias LogRecord = com.nttcom.moqwasm.ffi.LogRecord
typealias LogRecordKind = com.nttcom.moqwasm.ffi.LogRecordKind
typealias LogStream = com.nttcom.moqwasm.ffi.LogStream
typealias MediaSource = com.nttcom.moqwasm.ffi.MediaSource
typealias MediaSourceOptions = com.nttcom.moqwasm.ffi.MediaSourceOptions
typealias MoqException = com.nttcom.moqwasm.ffi.MoqException
typealias Object = com.nttcom.moqwasm.ffi.Object
typealias KeyRing = com.nttcom.moqwasm.ffi.KeyRing
typealias KeyRotationNeeded = com.nttcom.moqwasm.ffi.KeyRotationNeeded
typealias KeyRotationWatch = com.nttcom.moqwasm.ffi.KeyRotationWatch
typealias PlayerOptions = com.nttcom.moqwasm.ffi.PlayerOptions
typealias PlayerState = com.nttcom.moqwasm.ffi.PlayerState
typealias PlayerStats = com.nttcom.moqwasm.ffi.PlayerStats
typealias PlayerStatus = com.nttcom.moqwasm.ffi.PlayerStatus
typealias PublishDone = com.nttcom.moqwasm.ffi.PublishDone
typealias PublishTrackOptions = com.nttcom.moqwasm.ffi.PublishTrackOptions
typealias RemoteBroadcast = com.nttcom.moqwasm.ffi.RemoteBroadcast
typealias RemoteEventTimeline = com.nttcom.moqwasm.ffi.RemoteEventTimeline
typealias Rendition = com.nttcom.moqwasm.ffi.Rendition
typealias Retention = com.nttcom.moqwasm.ffi.Retention
typealias Session = com.nttcom.moqwasm.ffi.Session
typealias SessionEnd = com.nttcom.moqwasm.ffi.SessionEnd
typealias SubscribeFilter = com.nttcom.moqwasm.ffi.SubscribeFilter
typealias SubscribeOptions = com.nttcom.moqwasm.ffi.SubscribeOptions
typealias Subscription = com.nttcom.moqwasm.ffi.Subscription
typealias TokenRefreshException = com.nttcom.moqwasm.ffi.TokenRefreshException
typealias TokenRefresher = com.nttcom.moqwasm.ffi.TokenRefresher
typealias TrackKind = com.nttcom.moqwasm.ffi.TrackKind
typealias TrackQuery = com.nttcom.moqwasm.ffi.TrackQuery
typealias TrackWriter = com.nttcom.moqwasm.ffi.TrackWriter

/** What went wrong, for people; `message` is UniFFI's `reason=...` form of it. */
val MoqException.reason: String
    get() = when (this) {
        is com.nttcom.moqwasm.ffi.MoqException.Connect -> reason
        is com.nttcom.moqwasm.ffi.MoqException.Unauthorized -> reason
        is com.nttcom.moqwasm.ffi.MoqException.RequestRejected -> reason
        is com.nttcom.moqwasm.ffi.MoqException.SessionClosed -> reason
        is com.nttcom.moqwasm.ffi.MoqException.PublishTrack -> reason
        is com.nttcom.moqwasm.ffi.MoqException.CatalogParse -> reason
        is com.nttcom.moqwasm.ffi.MoqException.InvalidMedia -> reason
        is com.nttcom.moqwasm.ffi.MoqException.MediaStopped -> reason
        is com.nttcom.moqwasm.ffi.MoqException.InvalidArgument -> reason
        is com.nttcom.moqwasm.ffi.MoqException.Logging -> reason
        is com.nttcom.moqwasm.ffi.MoqException.Other -> reason
    }

/** Connects to a relay; see `com.nttcom.moqwasm.ffi.connect`. */
suspend fun connect(
    url: String,
    options: ConnectOptions,
    tokenRefresher: TokenRefresher? = null,
): Session = com.nttcom.moqwasm.ffi.connect(url, options, tokenRefresher)

/** Installs the process-wide log sink; see `com.nttcom.moqwasm.ffi.setLogSink`. */
fun setLogSink(level: LogLevel, spans: Boolean): LogStream =
    com.nttcom.moqwasm.ffi.setLogSink(level, spans)
