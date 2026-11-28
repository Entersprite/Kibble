#ifndef KIBBLE_HOST_FFI_H
#define KIBBLE_HOST_FFI_H

#include <stddef.h>
#include <stdint.h>

typedef struct KibbleHost KibbleHost;
typedef struct KibbleHostEvents KibbleHostEvents;
typedef struct KibbleHostRequest KibbleHostRequest;

typedef struct {
    const uint8_t *data;
    size_t size;
} KibbleHostBytes;

enum {
    KIBBLE_HOST_OK = 0,
    KIBBLE_HOST_OWNER_BUSY = 1,
    KIBBLE_HOST_INVALID = 2,
    KIBBLE_HOST_FAILED = 3,
    KIBBLE_HOST_PROVIDER_INACTIVE = 4,
    KIBBLE_HOST_OVERLOADED = 5,
    KIBBLE_HOST_PROVIDER_CONFLICT = 6,
    KIBBLE_HOST_EVENTS_PENDING = 7,
    KIBBLE_HOST_EVENTS_CLOSED = 8,
    KIBBLE_HOST_REQUEST_PENDING = 9
};

enum {
    KIBBLE_HOST_CONTROL = 0,
    KIBBLE_HOST_ACCOUNT_SNAPSHOT = 1,
    KIBBLE_HOST_EVENT_PAGE = 2,
    // Trusted browser setup. Never forward this lane to a client transport.
    KIBBLE_HOST_LINK_CAPTURE_INTENT = 3
};

// Writes a frame on success or a fixed machine-readable error code on failure.
// Invoked synchronously. The bytes are borrowed for the duration of the call.
typedef void (*KibbleHostOutput)(void *user, KibbleHostBytes bytes);
typedef void (*KibbleHostBinaryOutput)(void *user, KibbleHostBytes header, KibbleHostBytes body);

// Cookie get and absorb run synchronously on the Rust executor. They receive
// the provider scope without query parameters. Return zero on success. Get
// emits an optional Cookie header. Absorb receives the raw Set-Cookie fields.
typedef struct {
    void *user;
    int32_t (*get)(void *user, KibbleHostBytes scope, KibbleHostOutput output, void *output_user);
    int32_t (*absorb)(void *user, KibbleHostBytes scope, const KibbleHostBytes *fields, size_t count);
    void (*release)(void *user);
} KibbleHostCookies;

// All calls for one host are serialized by its owner, including destruction.
// Caller-owned inputs remain valid only for the duration of each call.
// An empty instance_id opens the installation identity under the service lease.
int32_t kibble_host_open(KibbleHostBytes directory, KibbleHostBytes instance_id, KibbleHost **out);
void kibble_host_close(KibbleHost *host);
int32_t kibble_host_bind(KibbleHost *host, KibbleHostBytes account_id, KibbleHostBytes path);

// Start takes ownership of cookies.user when the callbacks are supplied,
// including when startup is refused. Complete callbacks before reentering the
// host. Stop and close wait for the credential port to be released.
int32_t kibble_host_start_google(KibbleHost *host, KibbleHostBytes bootstrap, KibbleHostCookies cookies);
int32_t kibble_host_stop_google(KibbleHost *host, KibbleHostBytes account_id);

// Trusted provider bootstrap metadata, without a credential or client frame.
// A later start rechecks the revision and enabled state under the same owner.
int32_t kibble_host_google_start_targets(KibbleHost *host, KibbleHostOutput output, void *user);
// The trusted platform reports that preparation found no valid session.
// The complete target must still match the account before cleanup can begin.
int32_t kibble_host_google_preparation_lost_authentication(KibbleHost *host, KibbleHostBytes target);

// Trusted asynchronous custody. Enable after the platform can serve work.
// Next emits one operation or JSON null. Report consumes its opaque ticket.
int32_t kibble_host_enable_account_custody(KibbleHost *host);
int32_t kibble_host_next_custody_work(KibbleHost *host, KibbleHostOutput output, void *user);
int32_t kibble_host_report_custody_work(KibbleHost *host, KibbleHostBytes report);

// Trusted local notification host. Register takes ownership of callbacks.user
// even when refused. Wake is a signal only and may run on the service thread.
// Never reenter the service from a wake callback.
typedef struct {
    void *user;
    void (*wake)(void *user);
    void (*release)(void *user);
} KibbleHostNotificationCallbacks;
int32_t kibble_host_register_notifications(KibbleHost *host, KibbleHostBytes device,
    KibbleHostNotificationCallbacks callbacks);
int32_t kibble_host_unregister_notifications(KibbleHost *host);
int32_t kibble_host_notifications(KibbleHost *host, KibbleHostBytes request,
    KibbleHostOutput output, void *user);

// Trusted native call driver. Register follows the same wake lifetime as
// notifications. Drain media before unregistering. The work/report frames
// use private tickets and are never exposed to a client session.
int32_t kibble_host_register_call_driver(KibbleHost *host, KibbleHostBytes device,
    KibbleHostNotificationCallbacks callbacks);
int32_t kibble_host_unregister_call_driver(KibbleHost *host, KibbleHostBytes device);
int32_t kibble_host_next_call_work(KibbleHost *host, KibbleHostBytes device,
    KibbleHostOutput output, void *user);
int32_t kibble_host_report_call_work(KibbleHost *host, KibbleHostBytes device, KibbleHostBytes report);
// Continues the driver ticket on the owning provider. Retrieve the bounded
// status header and raw body with binary_next, then close the request.
int32_t kibble_host_call_signaling_start(KibbleHost *host, KibbleHostBytes header, KibbleHostBytes body,
    KibbleHostRequest **pending, KibbleHostOutput output, void *user);

// Session bytes are supplied by the trusted embedding host independently of
// the client request. A failed status may include a fixed outer error code.
int32_t kibble_host_exchange(KibbleHost *host, uint32_t lane, KibbleHostBytes request,
    KibbleHostBytes session, KibbleHostOutput output, void *user);

// Starts a control exchange without waiting on admission or provider I/O.
// A returned handle owns the reply, including a terminal error. Serialize
// next and close. Close abandons the caller and consumes the handle. A
// dispatched provider command still settles its durable receipt.
int32_t kibble_host_request_start(KibbleHost *host, KibbleHostBytes request, KibbleHostBytes session,
    KibbleHostRequest **pending, KibbleHostOutput output, void *user);
int32_t kibble_host_request_next(KibbleHostRequest *pending, KibbleHostOutput output, void *user);
void kibble_host_request_close(KibbleHostRequest *pending);

// Binary exchanges share the control mailbox and request lifetime. Header
// and body bytes remain independent. On failure, the body is empty and the
// header carries the outer error code rather than a service reply.
int32_t kibble_host_binary_start(KibbleHost *host, KibbleHostBytes header, KibbleHostBytes body,
    KibbleHostBytes session, KibbleHostRequest **pending, KibbleHostOutput output, void *user);
int32_t kibble_host_binary_next(KibbleHostRequest *pending, KibbleHostBinaryOutput output, void *user);

// Opening returns one committed page and a separately owned stream. Next
// returns a frame, a terminal error, closed, or pending. Serialize next and
// close for each handle. Close consumes exactly one returned handle.
int32_t kibble_host_events_open(KibbleHost *host, KibbleHostBytes request, KibbleHostBytes session,
    KibbleHostEvents **stream, KibbleHostOutput output, void *user);
int32_t kibble_host_events_next(KibbleHostEvents *stream, KibbleHostOutput output, void *user);
void kibble_host_events_close(KibbleHostEvents *stream);

#endif
