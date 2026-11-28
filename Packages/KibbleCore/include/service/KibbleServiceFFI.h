#ifndef KIBBLE_SERVICE_FFI_H
#define KIBBLE_SERVICE_FFI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

enum {
    KIBBLE_SERVICE_OK = 0,
    KIBBLE_SERVICE_INCOMPATIBLE_VERSION = 1,
    KIBBLE_SERVICE_OVERLOADED = 2,
    KIBBLE_SERVICE_DEADLINE_EXCEEDED = 3,
    KIBBLE_SERVICE_ACCOUNT_REQUIRED = 4,
    KIBBLE_SERVICE_NOT_AUTHORIZED = 5,
    KIBBLE_SERVICE_STALE_ACCOUNT = 6,
    KIBBLE_SERVICE_ACCOUNT_DISABLED = 7,
    KIBBLE_SERVICE_ACCOUNT_CLEANUP_PENDING = 8,
    KIBBLE_SERVICE_AUTHENTICATION_REQUIRED = 9,
    KIBBLE_SERVICE_UNSUPPORTED_OPERATION = 10
};

enum {
    KIBBLE_SERVICE_METADATA = 1,
    KIBBLE_SERVICE_LIST_ACCOUNTS = 2,
    KIBBLE_SERVICE_REORDER_ACCOUNTS = 3,
    KIBBLE_SERVICE_LIST_ACCOUNT_LINKS = 4,
    KIBBLE_SERVICE_ACCOUNT_LINK = 5,
    KIBBLE_SERVICE_RETRY_RECOVERY = 6,
    KIBBLE_SERVICE_SET_ENABLED = 7,
    KIBBLE_SERVICE_REMOVE = 8,
    KIBBLE_SERVICE_SIGN_OUT = 9,
    KIBBLE_SERVICE_POLICY = 10,
    KIBBLE_SERVICE_GET_OPERATION = 11,
    KIBBLE_SERVICE_RUNTIME = 12
};

enum {
    KIBBLE_AUTH_AVAILABLE = 0,
    KIBBLE_AUTH_ERASING = 1,
    KIBBLE_AUTH_REQUIRED = 2,
    KIBBLE_AUTH_UNKNOWN = 3
};

// Supplied by the service host's trusted context and current account record.
typedef struct {
    bool has_account;
    bool authorized;
    bool revision_matches;
    bool removing;
    bool enabled;
    bool changing;
    bool running;
    uint8_t authentication;
} KibbleAccountFacts;

typedef struct {
    uint32_t route;
    uint32_t failure;
} KibbleServiceAdmission;

uint32_t kibble_service_check_version(uint64_t current, uint64_t peer);
uint32_t kibble_service_check_availability(bool ready, bool expired);
KibbleServiceAdmission kibble_service_route_control(const uint8_t *operation, size_t len, KibbleAccountFacts facts);
uint32_t kibble_service_admit_stream(bool ready, KibbleAccountFacts facts);
uint32_t kibble_service_admit_binary(KibbleAccountFacts facts);

enum {
    KIBBLE_TRANSFER_OK = 0,
    KIBBLE_TRANSFER_INVALID_REQUEST = 1,
    KIBBLE_TRANSFER_FRAME_TOO_LARGE = 2,
    KIBBLE_TRANSFER_OPERATION_CONFLICT = 3
};

typedef struct {
    uint64_t next_offset;
    size_t count;
    uint32_t status;
    bool is_complete;
    bool identical_retry_required;
} KibbleTransferSpan;

uint32_t kibble_transfer_validate_chunk(bool writing, int64_t offset, int64_t count, size_t body_bytes);
KibbleTransferSpan kibble_transfer_read_span(int64_t offset, int64_t count, uint64_t length);
KibbleTransferSpan kibble_transfer_write_span(int64_t offset, int64_t count, uint64_t staged, uint64_t length);

typedef struct {
    size_t start;
    size_t end;
    bool escaped;
} KibbleServiceRequestField;

typedef struct {
    uint64_t major;
    uint64_t minor;
    KibbleServiceRequestField request_id;
    KibbleServiceRequestField account_id;
    KibbleServiceRequestField account_revision;
    KibbleServiceRequestField deadline;
    KibbleServiceRequestField operation;
    KibbleServiceRequestField payload;
    bool matched;
} KibbleServiceRequest;

// Input is borrowed for one call. Offsets are relative to the borrowed buffer.
// An optional field with end == 0 was absent or null. String spans include quotes.
KibbleServiceRequest kibble_service_inspect_request(const uint8_t *input, size_t len);

enum {
    KIBBLE_REPLY_SUCCESS = 0,
    KIBBLE_REPLY_FAILURE = 1,
    KIBBLE_REPLY_OPAQUE = 2,
};

typedef struct {
    const uint8_t *bytes;
    size_t count;
} KibbleServiceBytes;

typedef struct {
    KibbleServiceBytes request_id;
    KibbleServiceBytes account_id;
    KibbleServiceBytes account_revision;
    KibbleServiceBytes value;
    uint64_t major;
    uint64_t minor;
    bool has_account;
    bool has_revision;
    uint8_t kind;
} KibbleServiceReply;

typedef void (*KibbleServiceAppend)(void *context, const uint8_t *bytes, size_t count);

// Reply and input buffers live for the call. Text is UTF-8 and value is a
// single encoded JSON value (a full result object for KIBBLE_REPLY_OPAQUE).
// Each callback borrows its bytes only until it returns.
bool kibble_service_write_reply(const KibbleServiceReply *reply, void *context, KibbleServiceAppend append);

enum {
    KIBBLE_EVENT_PAGE_OK = 0,
    KIBBLE_EVENT_PAGE_INVALID_PAYLOAD = 1,
    KIBBLE_EVENT_PAGE_FRAME_TOO_LARGE = 2,
};

typedef struct {
    KibbleServiceBytes account_id;
    KibbleServiceBytes stream_id;
    uint64_t sequence;
} KibbleServiceCursorFacts;

typedef struct {
    KibbleServiceCursorFacts cursor;
    bool live;
} KibbleServiceEventFacts;

typedef struct {
    KibbleServiceCursorFacts checkpoint;
    KibbleServiceBytes bodies;
    KibbleServiceBytes snapshot;
    const KibbleServiceEventFacts *events;
    size_t count;
    bool has_more;
} KibbleServiceEventPage;

// The bodies field is one JSON array, with one value for each event fact.
// An empty snapshot buffer means absent. All output is provisional until OK.
uint8_t kibble_service_write_event_page(
    const KibbleServiceEventPage *page, void *context, KibbleServiceAppend append);

typedef struct {
    uint64_t first;
    uint64_t second;
} KibbleSubscriptionAttachment;

typedef struct {
    uint64_t ticket;
    uint8_t slot;
} KibbleSubscriptionHandle;

typedef struct {
    uint64_t ticket;
    KibbleSubscriptionAttachment attachment;
    bool attached;
} KibbleSubscriptionSlot;

// The host initializes this structure to zero and publishes its active slots.
// All mutations are synchronous and serialized by the owning account runtime.
typedef struct {
    uint64_t active;
    uint64_t last_ticket;
    KibbleSubscriptionSlot slots[64];
} KibbleSubscriptions;

typedef struct {
    size_t buffer;
    size_t replay_limit;
} KibbleSubscriptionPlan;

enum {
    KIBBLE_SUBSCRIPTION_ENQUEUED = 0,
    KIBBLE_SUBSCRIPTION_DROPPED = 1,
    KIBBLE_SUBSCRIPTION_TERMINATED = 2,
    KIBBLE_SUBSCRIPTION_UNKNOWN_DELIVERY = 3,
};

enum {
    KIBBLE_SUBSCRIPTION_KEEP = 0,
    KIBBLE_SUBSCRIPTION_REMOVE = 1,
    KIBBLE_SUBSCRIPTION_RESYNCHRONIZE = 2,
    KIBBLE_SUBSCRIPTION_END_INVALID = 3,
};

KibbleSubscriptionPlan kibble_subscriptions_plan(const KibbleSubscriptions *state);
KibbleSubscriptionHandle kibble_subscriptions_register(
    KibbleSubscriptions *state, bool attached, KibbleSubscriptionAttachment attachment);
bool kibble_subscriptions_remove(KibbleSubscriptions *state, KibbleSubscriptionHandle handle);
uint8_t kibble_subscriptions_delivery(KibbleSubscriptions *state, uint8_t slot, uint8_t result);
uint64_t kibble_subscriptions_close_attachment(KibbleSubscriptions *state, KibbleSubscriptionAttachment attachment);
uint64_t kibble_subscriptions_drain(KibbleSubscriptions *state);

typedef struct {
    uint32_t lease_seconds;
    uint32_t fence_seconds;
    uint32_t typing_seconds;
} KibbleClientInterestTiming;

typedef struct {
    bool retire_lease;
    bool forget_session;
} KibbleClientInterestExpiry;

enum {
    KIBBLE_CLIENT_ATTACH_INSTALL = 0,
    KIBBLE_CLIENT_ATTACH_REPLACE = 1,
    KIBBLE_CLIENT_ATTACH_RENEW = 2,
    KIBBLE_CLIENT_ATTACH_EXPIRED = 3,
    KIBBLE_CLIENT_ATTACH_OVERLOADED = 4,
};

enum {
    KIBBLE_CLIENT_HINT_APPLY = 0,
    KIBBLE_CLIENT_HINT_IGNORE = 1,
    KIBBLE_CLIENT_HINT_CONFLICT = 2,
    KIBBLE_CLIENT_HINT_OVERLOADED = 3,
};

KibbleClientInterestTiming kibble_client_interest_timing(void);
// A zero result indicates exhaustion or an invalid wire stamp.
uint64_t kibble_client_interest_next_revision(uint64_t revision);
uint64_t kibble_client_interest_stamp(const uint8_t *bytes, size_t count, double deadline_remaining);
uint8_t kibble_client_interest_attach(
    uint64_t generation, uint64_t previous, bool has_previous, bool has_lease, size_t retained, size_t leased);
KibbleClientInterestExpiry kibble_client_interest_expiry(bool has_lease, bool lease_elapsed, bool fence_elapsed);
uint8_t kibble_client_interest_hint(
    uint64_t sequence, uint64_t previous, bool has_previous, bool same_command, size_t scopes);

typedef struct {
    size_t limit;
    uint64_t last_ticket;
} KibbleAccountWatch;

typedef struct {
    size_t slot;
    size_t buffer;
} KibbleAccountWatchPlan;

KibbleAccountWatch kibble_account_watch_new(size_t limit);
// Zero slot values are free. A zero buffer means admission refused.
KibbleAccountWatchPlan kibble_account_watch_plan(const KibbleAccountWatch *watch, const uint64_t *slots, size_t count);
uint64_t kibble_account_watch_register(KibbleAccountWatch *watch, size_t index, uint64_t *slot);
bool kibble_account_watch_remove(uint64_t *slot, uint64_t ticket);
bool kibble_account_watch_visible(bool same_principal, bool account_granted);
bool kibble_account_watch_link_visible(
    bool can_link, bool same_principal, bool same_device, bool target_granted, bool terminal);
bool kibble_account_watch_ready(
    bool enabled, bool removing, bool authentication_required, bool current_instance, bool current_revision);
bool kibble_account_watch_snapshot(
    KibbleServiceBytes accounts, KibbleServiceBytes pending_links, void *context, KibbleServiceAppend append);

enum {
    KIBBLE_OPERATION_UNKNOWN = 0,
    KIBBLE_OPERATION_ACCEPTED = 1,
    KIBBLE_OPERATION_DISPATCHING = 2,
    KIBBLE_OPERATION_SUCCEEDED = 3,
    KIBBLE_OPERATION_FAILED = 4
};

uint32_t kibble_service_operation_state(const uint8_t *state, size_t len);

enum {
    KIBBLE_EVENT_UNKNOWN = 0,
    KIBBLE_EVENT_CONNECTION_STATE_CHANGED = 1,
    KIBBLE_EVENT_SELF_IDENTIFIED = 2,
    KIBBLE_EVENT_CONVERSATIONS_CHANGED = 3,
    KIBBLE_EVENT_CONVERSATION_UPDATED = 4,
    KIBBLE_EVENT_MEETING_METADATA_CHANGED = 5,
    KIBBLE_EVENT_MEETING_METADATA_LOADING_CHANGED = 6,
    KIBBLE_EVENT_CONVERSATION_REMOVED = 7,
    KIBBLE_EVENT_CONVERSATION_UNREAD_MARK_CHANGED = 8,
    KIBBLE_EVENT_CONVERSATION_NOTIFICATION_SETTINGS_CHANGED = 9,
    KIBBLE_EVENT_MESSAGE_RECEIVED = 10,
    KIBBLE_EVENT_MESSAGE_UPDATED = 11,
    KIBBLE_EVENT_MESSAGE_PINS_CHANGED = 12,
    KIBBLE_EVENT_MESSAGE_PINS_LOADED = 13,
    KIBBLE_EVENT_HISTORY_LOADED = 14,
    KIBBLE_EVENT_MENTION_BACKFILL_CHANGED = 15,
    KIBBLE_EVENT_MESSAGE_DELETED = 16,
    KIBBLE_EVENT_REACTION_CHANGED = 17,
    KIBBLE_EVENT_SCOPED_TYPING_CHANGED = 18,
    KIBBLE_EVENT_READ_RECEIPTS_CHANGED = 19,
    KIBBLE_EVENT_TYPING_CHANGED = 20,
    KIBBLE_EVENT_READ_STATE_CHANGED = 21,
    KIBBLE_EVENT_MEMBERS_CHANGED = 22,
    KIBBLE_EVENT_MEMBERS_RESOLVED = 23,
    KIBBLE_EVENT_PRESENCE_CHANGED = 24,
    KIBBLE_EVENT_STATUS_CHANGED = 25,
    KIBBLE_EVENT_CALENDAR_CHANGED = 26,
    KIBBLE_EVENT_AVAILABILITY_CHANGED = 27,
    KIBBLE_EVENT_THREAD_CHANGED = 28,
    KIBBLE_EVENT_UNREAD_THREADS_CHANGED = 29,
    KIBBLE_EVENT_GAP = 30,
    KIBBLE_EVENT_CONVERSATION_CLASSIFIED = 31,
    KIBBLE_EVENT_HISTORY_INVALIDATED = 32,
    KIBBLE_EVENT_CONVERSATION_HISTORY_INVALIDATED = 33,
    KIBBLE_EVENT_RESOURCE_SYNC_CHANGED = 34,
    KIBBLE_EVENT_BACKEND_ERROR = 35,
    KIBBLE_EVENT_MESSAGE_STAR_CHANGED = 36,
    KIBBLE_EVENT_UNSENT_MESSAGES_CHANGED = 37,
    KIBBLE_EVENT_CONVERSATION_SECTIONS_CHANGED = 38
};

enum {
    KIBBLE_WRITE_NO_WRITE = 0,
    KIBBLE_WRITE_SET_CONNECTION_STATE = 1,
    KIBBLE_WRITE_SET_LOCAL_MEMBER = 2,
    KIBBLE_WRITE_UPSERT_MEMBERS = 3,
    KIBBLE_WRITE_REPLACE_CONVERSATIONS = 4,
    KIBBLE_WRITE_UPSERT_CONVERSATION = 5,
    KIBBLE_WRITE_SET_MEETING_METADATA = 6,
    KIBBLE_WRITE_SET_MEETING_METADATA_LOADING = 7,
    KIBBLE_WRITE_REMOVE_CONVERSATION = 8,
    KIBBLE_WRITE_SET_CONVERSATION_UNREAD_MARK = 9,
    KIBBLE_WRITE_SET_CONVERSATION_NOTIFICATION_SETTINGS = 10,
    KIBBLE_WRITE_UPSERT_MESSAGE_KEEPING_REACTIONS = 11,
    KIBBLE_WRITE_MARK_UNREAD = 12,
    KIBBLE_WRITE_INVALIDATE_MESSAGE_PINS = 13,
    KIBBLE_WRITE_REPLACE_MESSAGE_PINS = 14,
    KIBBLE_WRITE_UPSERT_HISTORY = 15,
    KIBBLE_WRITE_UPSERT_HISTORY_KEEPING_REACTIONS = 16,
    KIBBLE_WRITE_RECONCILE_THREAD = 17,
    KIBBLE_WRITE_SET_MENTION_BACKFILL = 18,
    KIBBLE_WRITE_MARK_MESSAGE_DELETED = 19,
    KIBBLE_WRITE_SET_REACTIONS = 20,
    KIBBLE_WRITE_SET_SCOPED_TYPING = 21,
    KIBBLE_WRITE_SET_READ_RECEIPTS = 22,
    KIBBLE_WRITE_SET_TYPING = 23,
    KIBBLE_WRITE_SET_READ_STATE = 24,
    KIBBLE_WRITE_SET_MEMBERSHIP = 25,
    KIBBLE_WRITE_SET_PRESENCE = 26,
    KIBBLE_WRITE_SET_STATUS = 27,
    KIBBLE_WRITE_SET_CALENDAR = 28,
    KIBBLE_WRITE_SET_AVAILABILITY = 29,
    KIBBLE_WRITE_APPLY_THREAD_CHANGE = 30,
    KIBBLE_WRITE_SET_UNREAD_THREADS = 31,
    KIBBLE_WRITE_CLASSIFY_CONVERSATION = 32,
    KIBBLE_WRITE_INVALIDATE_REPLICA_HISTORY = 33,
    KIBBLE_WRITE_INVALIDATE_CONVERSATION_HISTORY = 34,
    KIBBLE_WRITE_SET_RESOURCE_SYNC_STATUS = 35,
    KIBBLE_WRITE_SET_LAST_ERROR = 36,
    KIBBLE_WRITE_CLEAR_LAST_ERROR = 37
};

enum {
    KIBBLE_EFFECT_NO_EFFECT = 0,
    KIBBLE_EFFECT_RELOAD_CONVERSATIONS = 1,
    KIBBLE_EFFECT_RELOAD_MESSAGES = 2,
    KIBBLE_EFFECT_ANNOUNCE_ARRIVAL = 3,
    KIBBLE_EFFECT_WITHDRAW_ANNOUNCEMENTS = 4,
    KIBBLE_EFFECT_WITHDRAW_ALL_ANNOUNCEMENTS = 5
};

enum {
    KIBBLE_CONNECTION_IDLE = 0,
    KIBBLE_CONNECTION_CONNECTING = 1,
    KIBBLE_CONNECTION_CONNECTED = 2,
    KIBBLE_CONNECTION_RECONNECTING = 3,
    KIBBLE_CONNECTION_DISCONNECTED = 4,
    KIBBLE_CONNECTION_UNKNOWN = 5
};

typedef struct {
    uint8_t event;
    uint8_t connection;
    bool reply;
    bool deleted;
    bool pin_activity;
    bool history_keeps_reactions;
    bool history_complete;
    bool history_scoped_to_thread;
    bool thread_change_known;
    bool gap_conversation;
} KibbleReductionInput;

typedef struct {
    uint8_t first;
    uint8_t second;
    uint8_t third;
    uint8_t fourth;
    uint8_t effect;
} KibbleReductionPlan;

KibbleReductionPlan kibble_service_reduce(KibbleReductionInput event);

enum {
    KIBBLE_RUNTIME_START = 0,
    KIBBLE_RUNTIME_QUARANTINE = 1,
    KIBBLE_RUNTIME_STOP = 2,
    KIBBLE_RUNTIME_DRAINED = 3
};

enum {
    KIBBLE_RUNTIME_IGNORE = 0,
    KIBBLE_RUNTIME_PROCEED = 1,
    KIBBLE_RUNTIME_WAIT_FOR_DRAIN = 2
};

enum {
    KIBBLE_RUNTIME_READY = 0,
    KIBBLE_RUNTIME_DISABLED = 1,
    KIBBLE_RUNTIME_CLEANUP_PENDING = 2
};

typedef struct {
    uint64_t epoch;
    uint8_t phase;
    bool stopped;
    bool quarantined;
} KibbleRuntimeState;

typedef struct {
    KibbleRuntimeState state;
    uint8_t decision;
} KibbleRuntimeTransition;

KibbleRuntimeState kibble_runtime_new(void);
KibbleRuntimeTransition kibble_runtime_transition(KibbleRuntimeState state, uint8_t command);
uint8_t kibble_runtime_access(KibbleRuntimeState state, uint64_t epoch, bool belongs_to_runtime, bool transport);

enum {
    KIBBLE_PROVIDER_ERROR_OTHER = 0,
    KIBBLE_PROVIDER_ERROR_NOT_AUTHENTICATED = 1,
    KIBBLE_PROVIDER_ERROR_SESSION_EXPIRED = 2,
    KIBBLE_PROVIDER_ERROR_TRANSPORT = 3,
    KIBBLE_PROVIDER_ERROR_SERVER = 4,
    KIBBLE_PROVIDER_ERROR_RATE_LIMITED = 5
};

enum {
    KIBBLE_STARTUP_REPORT = 0,
    KIBBLE_STARTUP_QUARANTINE = 1,
    KIBBLE_STARTUP_RETRY = 2
};

enum {
    KIBBLE_PROVIDER_BACKEND_ERROR = 1,
    KIBBLE_PROVIDER_RESOURCE_ERROR = 2,
    KIBBLE_PROVIDER_IDENTITY = 3
};

typedef struct {
    int64_t seconds;
    int64_t attoseconds;
} KibbleRetryDelay;

typedef struct {
    int64_t status;
    KibbleRetryDelay retry_after;
    uint8_t kind;
} KibbleProviderError;

typedef struct {
    KibbleRetryDelay wait;
    uint8_t action;
} KibbleStartupFailurePlan;

KibbleStartupFailurePlan kibble_runtime_startup_failure(bool installed, uint64_t attempt, KibbleProviderError error);
bool kibble_runtime_accepts_provider_signal(uint8_t signal, KibbleProviderError error, bool identity_matches);

typedef struct {
    size_t previous_bytes;
    size_t next_bytes;
} KibbleProviderCheckpoints;

bool kibble_provider_accepts_ingress(size_t events, size_t conversations, size_t removals,
                                     KibbleProviderCheckpoints checkpoints);
bool kibble_provider_accepts_storage(size_t id_bytes, size_t events, KibbleProviderCheckpoints checkpoints);
bool kibble_provider_fits_projection(size_t encoded_bytes);
// A zero delay means the resource failure should be reported.
uint32_t kibble_runtime_reconciliation_delay(size_t attempt, bool overloaded);

typedef struct {
    size_t active;
    size_t background;
} KibbleWorkUsage;

typedef struct {
    size_t total;
    size_t per_owner;
    size_t interactive_reserve;
    size_t maximum_bypasses;
} KibbleWorkLimits;

typedef struct {
    KibbleWorkUsage owner;
    size_t bypasses;
    bool interactive;
    bool present;
} KibbleWorkWaiter;

typedef struct {
    size_t index;
    size_t bypassed;
    bool found;
    bool interactive;
    bool did_bypass;
} KibbleWorkSelection;

typedef KibbleWorkWaiter (*KibbleReadWorkWaiter)(void *, size_t);
KibbleWorkLimits kibble_work_limits(size_t total, size_t per_owner, size_t reserve, size_t maximum_bypasses);
bool kibble_work_admits(KibbleWorkLimits limits, KibbleWorkUsage overall, KibbleWorkUsage owner, bool interactive);
KibbleWorkSelection kibble_work_select(KibbleWorkLimits limits, KibbleWorkUsage overall, size_t count,
                                     void *context, KibbleReadWorkWaiter read);

enum {
    KIBBLE_RESTORE_INACTIVE = 0,
    KIBBLE_RESTORE_START = 1,
    KIBBLE_RESTORE_REMOVE = 2,
    KIBBLE_RESTORE_ERASE_AUTHENTICATION = 3
};

enum {
    KIBBLE_ACCOUNT_BEGIN_ERASURE = 1,
    KIBBLE_ACCOUNT_RESUME_ERASURE = 2,
    KIBBLE_ACCOUNT_ALREADY_REQUIRED = 3,
    KIBBLE_ACCOUNT_RESTART_RUNTIME = 4,
    KIBBLE_ACCOUNT_CLEANUP_PENDING = 5,
    KIBBLE_ACCOUNT_OVERLOADED = 6,
    KIBBLE_ACCOUNT_UNSUPPORTED = 7
};

enum {
    KIBBLE_INCIDENT_IGNORE = 0,
    KIBBLE_INCIDENT_DEFER = 1,
    KIBBLE_INCIDENT_ERASE_AUTHENTICATION = 2,
    KIBBLE_INCIDENT_STOP_RUNTIME = 3
};

typedef struct {
    bool shutting_down;
    bool removing;
    bool generation_matches;
    bool instance_matches;
    bool maintaining;
    bool changing;
    bool authentication_fault;
} KibbleAccountIncidentFacts;

enum {
    KIBBLE_CLEANUP_DRAIN_RUNTIME = 1,
    KIBBLE_CLEANUP_CONFIRM_AUTHENTICATION_INTENT = 2,
    KIBBLE_CLEANUP_RETIRE_CREDENTIALS = 3,
    KIBBLE_CLEANUP_ERASE_TRANSFERS = 4,
    KIBBLE_CLEANUP_ERASE_PROJECTION = 5,
    KIBBLE_CLEANUP_REQUIRE_SIGN_IN = 6,
    KIBBLE_CLEANUP_COMMIT_REMOVAL_INTENT = 7,
    KIBBLE_CLEANUP_FINISH_LINKS = 8,
    KIBBLE_CLEANUP_FORGET_SETTINGS = 9,
    KIBBLE_CLEANUP_COMPLETE_REMOVAL = 10
};

uint8_t kibble_account_restore(uint8_t state, bool enabled, bool removing);
uint8_t kibble_account_authentication_action(uint8_t state, bool sign_out, bool removing, bool busy);
bool kibble_account_can_erase_authentication(uint8_t state, bool removing, bool changing, bool generation_matches);
uint8_t kibble_account_runtime_incident(KibbleAccountIncidentFacts facts);
uint8_t kibble_account_cleanup_step(bool removing, bool forget_settings, uint8_t index);

enum {
    KIBBLE_LINK_PENDING_CAPTURE = 1
};

enum {
    KIBBLE_LINK_RESTORE_IGNORE = 0,
    KIBBLE_LINK_RESTORE_RESUME = 1,
    KIBBLE_LINK_RESTORE_CANCEL = 2
};

enum {
    KIBBLE_LINK_UNSUPPORTED = 0,
    KIBBLE_LINK_RETURN = 1,
    KIBBLE_LINK_FINALIZE_COMMIT = 2,
    KIBBLE_LINK_FINALIZE_DUPLICATE = 3,
    KIBBLE_LINK_CANCEL = 4,
    KIBBLE_LINK_VERIFY = 5,
    KIBBLE_LINK_INSTALL = 6
};

uint8_t kibble_link_phase(const uint8_t *value, size_t len);
bool kibble_link_is_terminal(uint8_t phase);
bool kibble_link_capture(uint8_t phase, bool expired);
uint8_t kibble_link_restore(uint8_t phase, bool expired);
uint8_t kibble_link_advance(uint8_t phase, bool cancel, bool expired);
uint8_t kibble_link_cleanup_step(uint8_t action, bool has_previous, uint8_t index);
uint8_t kibble_link_install_step(uint8_t index);

#endif
