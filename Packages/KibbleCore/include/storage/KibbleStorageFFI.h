#ifndef KIBBLE_STORAGE_FFI_H
#define KIBBLE_STORAGE_FFI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct sqlite3 sqlite3;

enum {
    KIBBLE_STORAGE_OK = 0,
    KIBBLE_STORAGE_SQLITE = 1,
    KIBBLE_STORAGE_CONFLICT = 2,
    KIBBLE_STORAGE_UNKNOWN = 3,
    KIBBLE_STORAGE_EXPIRED = 4,
    KIBBLE_STORAGE_INVALID = 5,
    KIBBLE_STORAGE_OVERLOADED = 6,
    KIBBLE_STORAGE_CODEC = 7,
    KIBBLE_STORAGE_UNCERTAIN = 8,
    KIBBLE_STORAGE_RESYNCHRONIZATION_REQUIRED = 9,
    KIBBLE_STORAGE_NOT_AUTHORIZED = 10,
    KIBBLE_STORAGE_DUPLICATE = 11,
    KIBBLE_STORAGE_CLEARED_HISTORY = 12,
    KIBBLE_STORAGE_STALE_ACCOUNT = 13,
    KIBBLE_STORAGE_FRAME_TOO_LARGE = 14,
    KIBBLE_STORAGE_HISTORY_UNAVAILABLE = 15,
    KIBBLE_STORAGE_HISTORY_EXHAUSTED = 16,
    KIBBLE_STORAGE_PIN_SNAPSHOT_TOO_LARGE = 17,
    KIBBLE_STORAGE_INCOMPATIBLE_VERSION = 18,
    KIBBLE_STORAGE_REVISION_CONFLICT = 19
};

enum {
    KIBBLE_BIRTH_LEGACY = 0,
    KIBBLE_BIRTH_TIMED = 1,
    KIBBLE_BIRTH_INVALID = 2
};

typedef struct {
    const uint8_t *data;
    size_t count;
} KibbleStorageBytes;

typedef struct {
    KibbleStorageBytes bytes;
    bool present;
} KibbleStorageOptionalBytes;

typedef struct {
    uint32_t code;
    int32_t sqlite_code;
} KibbleStorageStatus;

typedef struct {
    KibbleStorageStatus status;
    bool rebuild_media;
} KibbleStorageInitialization;

// Requires an active write transaction and SQLite foreign keys enabled.
KibbleStorageInitialization kibble_storage_initialize_account(sqlite3 *db, KibbleStorageBytes proposed_stream);

typedef struct {
    double maximum_age;
    int64_t journal_bytes;
    int64_t operation_count;
    int64_t operation_bytes;
    int64_t legacy_operation_count;
} KibbleStorageLimits;

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes intent;
    KibbleStorageBytes accepted;
    double birth;
    uint32_t birth_kind;
} KibbleStorageReserve;

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes value;
    bool valid;
} KibbleStorageReplacement;

typedef bool (*KibbleStorageRead)(void *, KibbleStorageBytes);
typedef KibbleStorageReplacement (*KibbleStorageInspect)(void *, KibbleStorageBytes);
typedef double (*KibbleStorageClock)(void *);

// Each call borrows the serialized SQLite connection synchronously. Mutations
// require an active host transaction. Callbacks cannot reenter the connection.
// An inspect callback's result is borrowed until the next callback or return.
KibbleStorageStatus kibble_storage_operation(sqlite3 *db, KibbleStorageBytes id, void *context, KibbleStorageRead read);
KibbleStorageStatus kibble_storage_reserve(sqlite3 *db, KibbleStorageReserve input, KibbleStorageLimits limits,
                                         void *context, KibbleStorageRead read, KibbleStorageClock clock);
KibbleStorageStatus kibble_storage_finish(sqlite3 *db, KibbleStorageBytes id, KibbleStorageBytes value,
                                        KibbleStorageBytes unknown, int64_t maximum_bytes);
KibbleStorageStatus kibble_storage_recover(sqlite3 *db, void *context, KibbleStorageInspect inspect);
KibbleStorageStatus kibble_storage_prune(sqlite3 *db, KibbleStorageLimits limits, double now);
KibbleStorageStatus kibble_storage_append_journal(sqlite3 *db, KibbleStorageBytes event, bool live,
                                                int64_t retention, double maximum_age, double now);

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageOptionalBytes previous;
    KibbleStorageOptionalBytes checkpoint;
} KibbleStorageProviderBatch;

typedef struct {
    double edited_at;
    bool has_edit;
    bool deleted;
} KibbleStorageMessageVersion;

// The comparator preserves canonical equality of legacy Swift IDs.
typedef bool (*KibbleStorageEquivalentID)(KibbleStorageBytes, KibbleStorageBytes);
KibbleStorageStatus kibble_storage_provider_checkpoint(sqlite3 *db, void *context, KibbleStorageRead read);
KibbleStorageStatus kibble_storage_check_provider_batch(sqlite3 *db, KibbleStorageProviderBatch batch,
                                                      KibbleStorageEquivalentID equivalent_id);
KibbleStorageStatus kibble_storage_commit_provider_checkpoint(sqlite3 *db, KibbleStorageProviderBatch batch);
bool kibble_storage_accepts_message_version(KibbleStorageMessageVersion current, KibbleStorageMessageVersion incoming);

typedef struct {
    int64_t sequence;
    KibbleStorageBytes conversation;
    KibbleStorageOptionalBytes message;
    double position;
    bool has_position;
} KibbleStorageNotification;

typedef struct {
    int64_t checkpoint;
    bool reset;
} KibbleStorageNotificationPage;

typedef struct {
    KibbleStorageStatus status;
    KibbleStorageNotificationPage page;
} KibbleStorageNotificationReadResult;

typedef bool (*KibbleStorageReadNotification)(void *, KibbleStorageNotification);
KibbleStorageStatus kibble_storage_append_notification(sqlite3 *db, KibbleStorageBytes conversation,
                                                      KibbleStorageOptionalBytes message, double position,
                                                      bool has_position);
KibbleStorageStatus kibble_storage_initialize_notifications(sqlite3 *db, KibbleStorageBytes device);
// A page requires a transaction to read device, state, and outbox at one point in time.
KibbleStorageNotificationReadResult kibble_storage_notifications(sqlite3 *db, KibbleStorageBytes device,
                                                                void *context, KibbleStorageReadNotification read);
KibbleStorageStatus kibble_storage_acknowledge_notifications(sqlite3 *db, KibbleStorageBytes device, int64_t through);

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes conversation;
    KibbleStorageOptionalBytes local_id;
    double created_at;
} KibbleStorageMessageIdentity;

typedef struct {
    KibbleStorageMessageIdentity identity;
    KibbleStorageBytes thread;
    KibbleStorageBytes sender;
    KibbleStorageBytes text;
    KibbleStorageBytes reactions;
    KibbleStorageBytes attachments;
    KibbleStorageBytes mentions;
    KibbleStorageBytes links;
    KibbleStorageBytes cards;
    KibbleStorageOptionalBytes call_status;
    KibbleStorageOptionalBytes call_metadata;
    KibbleStorageOptionalBytes content;
    KibbleStorageOptionalBytes activity;
    double edited_at;
    bool has_edit;
    bool deleted;
    bool reply;
} KibbleStorageMessageRow;

// Prepare and persist in the same write transaction. The host supplies the
// established codec and checks typed equality of a surviving legacy row.
KibbleStorageStatus kibble_storage_prepare_message(sqlite3 *db, KibbleStorageMessageIdentity message);
KibbleStorageStatus kibble_storage_persist_message(sqlite3 *db, KibbleStorageMessageRow message);
KibbleStorageStatus kibble_storage_verify_message_history(sqlite3 *db, KibbleStorageBytes id);
KibbleStorageStatus kibble_storage_advance_message_activity(sqlite3 *db, KibbleStorageMessageIdentity message);
KibbleStorageStatus kibble_storage_tombstone_message(sqlite3 *db, KibbleStorageBytes id);
KibbleStorageStatus kibble_storage_set_reactions(sqlite3 *db, KibbleStorageBytes id, KibbleStorageBytes reactions);
KibbleStorageStatus kibble_storage_invalidate_pins(sqlite3 *db, KibbleStorageBytes conversation);
KibbleStorageStatus kibble_storage_set_read_state(sqlite3 *db, KibbleStorageBytes conversation,
                                                 double at, int64_t unread);
KibbleStorageStatus kibble_storage_mark_unread(sqlite3 *db, KibbleStorageBytes conversation,
                                               KibbleStorageBytes sender, double at,
                                               KibbleStorageEquivalentID equivalent_id);

typedef struct {
    KibbleStorageStatus status;
    uint64_t sequence;
} KibbleStorageAccountCheckpoint;

KibbleStorageAccountCheckpoint kibble_storage_account_checkpoint(sqlite3 *db, void *context,
                                                                 KibbleStorageRead read);

typedef struct {
    bool cursor_matches;
    uint64_t after;
    uint64_t end;
    int64_t limit;
} KibbleStorageJournalInput;

typedef struct {
    KibbleStorageStatus status;
    uint64_t delivered;
    bool has_more;
    bool replace;
} KibbleStorageJournalResult;

typedef bool (*KibbleStorageReadEvent)(void *, uint64_t, KibbleStorageBytes);
KibbleStorageJournalResult kibble_storage_read_journal(sqlite3 *db, KibbleStorageJournalInput input,
                                                      void *context, KibbleStorageReadEvent read);

enum {
    KIBBLE_QUERY_CONVERSATIONS = 0,
    KIBBLE_QUERY_CONVERSATION = 1,
    KIBBLE_QUERY_MEMBERSHIP = 2,
    KIBBLE_QUERY_MESSAGE = 3,
    KIBBLE_QUERY_MESSAGE_LOCATION = 4,
    KIBBLE_QUERY_RECENT_HISTORY = 5,
    KIBBLE_QUERY_MEMBERS = 6,
    KIBBLE_QUERY_NOTIFICATION_MEMBERS = 7,
    KIBBLE_QUERY_LOCAL_MEMBER = 8,
    KIBBLE_QUERY_CONNECTION_STATE = 9,
    KIBBLE_QUERY_RESOURCE_STATUSES = 10,
    KIBBLE_QUERY_PINS = 11,
    KIBBLE_QUERY_NOTIFICATION_MEMBER_LIMIT = 16,
};

typedef struct {
    uint32_t kind;
    KibbleStorageOptionalBytes id;
    int64_t limit;
} KibbleProjectionQuery;

typedef struct {
    const char *sql;
    int64_t limit;
} KibbleProjectionPlan;

// The SQL string is static. Bind the optional ID first, then the limit if nonzero.
KibbleProjectionPlan kibble_storage_projection_plan(KibbleProjectionQuery query);

typedef struct {
    KibbleStorageOptionalBytes conversation;
    KibbleStorageOptionalBytes before;
    double before_time;
    int64_t limit;
} KibbleProjectionCallHistory;

// Bind conversation, timestamp, cursor message and plan.limit in that order.
KibbleProjectionPlan kibble_storage_call_history_plan(KibbleProjectionCallHistory query);

enum {
    KIBBLE_MEDIA_MESSAGE = 0,
    KIBBLE_MEDIA_PIN = 1,
    KIBBLE_MEDIA_MEMBER = 2,
    KIBBLE_MEDIA_CONVERSATION = 3,
};

enum {
    KIBBLE_MEDIA_TABLE_MESSAGE = 0,
    KIBBLE_MEDIA_TABLE_MEMBER = 1,
    KIBBLE_MEDIA_TABLE_CONVERSATION = 2,
    KIBBLE_MEDIA_QUERY_ROW = 0,
    KIBBLE_MEDIA_QUERY_IDS = 1,
    KIBBLE_MEDIA_QUERY_VISIBLE = 2,
};

enum {
    KIBBLE_MEDIA_PRUNE_ORPHANS = 0,
    KIBBLE_MEDIA_CLEAR_MESSAGES = 1,
    KIBBLE_MEDIA_CLEAR_SCOPED_MESSAGES = 2,
    KIBBLE_MEDIA_REMOVE_CONVERSATION = 3,
    KIBBLE_MEDIA_RETAIN_PINS = 4,
    KIBBLE_MEDIA_TRIM = 5,
};

typedef struct {
    uint32_t kind;
    KibbleStorageBytes id;
    KibbleStorageBytes conversation;
} KibbleMediaOrigin;

typedef struct {
    KibbleMediaOrigin origin;
    bool canonical;
    double created_at;
    double expiry;
    double touched_at;
} KibbleMediaFacts;

typedef struct {
    KibbleStorageBytes key;
    KibbleStorageBytes value;
    KibbleStorageBytes new_version;
    KibbleStorageOptionalBytes remote_image_scheme;
} KibbleMediaCandidate;

typedef struct {
    KibbleStorageStatus status;
    bool value;
} KibbleStorageMediaBoolean;

const char *kibble_storage_media_sql(uint32_t table, uint32_t mode);
KibbleStorageStatus kibble_storage_replace_media(sqlite3 *db, KibbleMediaFacts facts,
                                                 const KibbleMediaCandidate *candidates, size_t count);
KibbleStorageMediaBoolean kibble_storage_current_media(sqlite3 *db, KibbleStorageBytes key,
                                                      KibbleMediaOrigin origin, KibbleStorageBytes version, double now);
KibbleStorageMediaBoolean kibble_storage_has_media_origin(sqlite3 *db, uint32_t table, KibbleStorageBytes id);
KibbleStorageStatus kibble_storage_remove_message_media(sqlite3 *db, KibbleStorageBytes id, bool pinned);
KibbleStorageStatus kibble_storage_purge_media(sqlite3 *db, uint32_t operation, KibbleStorageBytes conversation,
                                               const KibbleStorageBytes *ids, size_t count);
KibbleStorageStatus kibble_storage_remember_upload(sqlite3 *db, KibbleStorageBytes id, KibbleStorageBytes conversation,
                                                  KibbleStorageBytes value, double now, double expiry);
KibbleStorageStatus kibble_storage_uploaded_attachment(sqlite3 *db, KibbleStorageBytes id,
                                                       KibbleStorageBytes conversation, double now,
                                                       void *context, KibbleStorageRead read);

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes principal;
    KibbleStorageBytes identity;
} KibbleRegistryAccount;

typedef struct {
    KibbleStorageStatus status;
    int64_t revision;
} KibbleRegistryRemovalRevision;

KibbleStorageStatus kibble_storage_registry_accounts(sqlite3 *db, void *context, KibbleStorageRead read);
KibbleStorageStatus kibble_storage_registry_account(sqlite3 *db, KibbleStorageBytes id,
                                                   void *context, KibbleStorageRead read);
KibbleStorageStatus kibble_storage_registry_save(sqlite3 *db, KibbleRegistryAccount account,
                                                KibbleStorageBytes record, bool removing,
                                                KibbleStorageEquivalentID equivalent_id);
KibbleStorageStatus kibble_storage_registry_remove(sqlite3 *db, KibbleStorageBytes id,
                                                  KibbleRegistryAccount stored, bool has_stored,
                                                  KibbleStorageEquivalentID equivalent_id);
KibbleRegistryRemovalRevision kibble_storage_registry_removal_revision(sqlite3 *db);
KibbleStorageStatus kibble_storage_registry_validate_link(sqlite3 *db, KibbleStorageBytes principal,
                                                         KibbleStorageBytes identity, int64_t admitted);

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes principal;
    KibbleStorageBytes device;
    KibbleStorageBytes operation;
    KibbleStorageBytes record;
    KibbleStorageBytes phase;
    double birth;
    bool has_birth;
} KibbleRegistryLink;

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes principal;
    double birth;
    uint32_t birth_kind;
} KibbleLinkAdmission;

KibbleStorageStatus kibble_storage_registry_links(sqlite3 *db, void *context, KibbleStorageRead read);
KibbleStorageStatus kibble_storage_registry_link(sqlite3 *db, KibbleStorageBytes id,
                                                void *context, KibbleStorageRead read);
KibbleStorageStatus kibble_storage_registry_save_link(sqlite3 *db, KibbleRegistryLink link,
                                                     void *context, KibbleStorageRead validate);
KibbleStorageStatus kibble_storage_registry_prune_links(sqlite3 *db, KibbleStorageLimits limits,
                                                       double now, void *context, KibbleStorageRead read);
KibbleStorageStatus kibble_storage_registry_admit_link(sqlite3 *db, KibbleLinkAdmission admission,
                                                       KibbleStorageLimits limits, double now);

enum {
    KIBBLE_PROJECTION_CONNECTION = 1,
    KIBBLE_PROJECTION_LOCAL_MEMBER = 2,
    KIBBLE_PROJECTION_LAST_ERROR = 3,
    KIBBLE_PROJECTION_AVAILABILITY = 4,
    KIBBLE_PROJECTION_MEETING_LOADING = 5,
    KIBBLE_PROJECTION_MENTION_BACKFILL = 6,
    KIBBLE_PROJECTION_RESOURCE_SYNC = 7,
    KIBBLE_PROJECTION_CLEAR_EPHEMERAL = 8
};

typedef struct {
    KibbleStorageBytes key;
    KibbleStorageOptionalBytes value;
    int64_t count;
    uint8_t kind;
    bool flag;
} KibbleProjectionState;

KibbleStorageStatus kibble_storage_write_projection_state(sqlite3 *db, KibbleProjectionState state);
KibbleStorageStatus kibble_storage_set_meeting_metadata(sqlite3 *db, KibbleStorageBytes conversation,
                                                       KibbleStorageBytes kind, KibbleStorageOptionalBytes value);
KibbleStorageStatus kibble_storage_replace_pins(sqlite3 *db, KibbleStorageBytes conversation, KibbleStorageBytes value);
KibbleStorageStatus kibble_storage_invalidate_replica_history(sqlite3 *db);
KibbleStorageStatus kibble_storage_invalidate_conversation_history(sqlite3 *db, const KibbleStorageBytes *ids,
                                                                   size_t count);
KibbleStorageStatus kibble_storage_reconcile_thread(sqlite3 *db, KibbleStorageBytes conversation,
                                                    KibbleStorageBytes thread, const KibbleStorageBytes *keeping,
                                                    size_t count);

typedef struct {
    KibbleStorageBytes conversation;
    KibbleStorageBytes thread;
    KibbleStorageBytes member;
    int64_t version;
    bool has_version;
    bool typing;
} KibbleScopedTyping;

typedef struct {
    KibbleStorageBytes member;
    int64_t micros;
    bool representable;
} KibbleReceiptPosition;

KibbleStorageStatus kibble_storage_set_scoped_typing(sqlite3 *db, KibbleScopedTyping update);
KibbleStorageStatus kibble_storage_set_typing(sqlite3 *db, KibbleStorageBytes conversation, KibbleStorageBytes member,
                                              bool typing);
KibbleStorageStatus kibble_storage_clear_typing(sqlite3 *db);
KibbleStorageStatus kibble_storage_set_read_receipts(sqlite3 *db, KibbleStorageBytes conversation, bool enabled,
                                                     bool has_enabled, const KibbleReceiptPosition *positions,
                                                     size_t count);

enum {
    KIBBLE_THREAD_COUNTED = 1,
    KIBBLE_THREAD_READ = 2,
    KIBBLE_THREAD_MARKED_UNREAD = 3,
    KIBBLE_THREAD_FOLLOWED = 4
};

typedef struct {
    KibbleStorageBytes conversation;
    KibbleStorageBytes thread;
    double timestamp;
    int64_t messages;
    int64_t unread;
    uint8_t kind;
    bool has_value;
    bool followed;
} KibbleThreadChange;

KibbleStorageStatus kibble_storage_apply_thread_change(sqlite3 *db, KibbleThreadChange update);
KibbleStorageStatus kibble_storage_set_unread_threads(sqlite3 *db, KibbleStorageBytes conversation, bool unread);

typedef struct {
    double value;
    bool present;
} KibbleStorageOptionalTime;

typedef struct {
    KibbleStorageStatus status;
    bool has_thread;
    int64_t reply_count;
    KibbleStorageOptionalTime last_activity;
    KibbleStorageOptionalTime read_position;
    KibbleStorageOptionalTime marked_unread_at;
    int64_t unread_count;
    bool has_unread_count;
    bool followed;
    bool unread;
} KibbleStorageThreadSummary;

KibbleStorageThreadSummary kibble_storage_notification_thread(sqlite3 *db, KibbleStorageBytes conversation,
                                                           KibbleStorageBytes thread, void *context,
                                                           KibbleStorageRead read_replier);

typedef struct {
    KibbleStorageBytes phase;
    KibbleStorageOptionalTime birth;
    bool valid;
} KibbleLegacyLinkFields;

// A returned phase buffer remains live until the next invocation or return.
typedef KibbleLegacyLinkFields (*KibbleInspectLegacyLink)(void *, KibbleStorageBytes);
KibbleStorageStatus kibble_storage_initialize_registry(sqlite3 *db, void *context,
                                                       KibbleInspectLegacyLink inspect);

typedef struct {
    KibbleStorageBytes principal;
    KibbleStorageOptionalBytes identity;
} KibbleRegistryPolicyTarget;

typedef struct {
    KibbleStorageStatus status;
    int64_t revision;
} KibbleRegistryPolicyRevision;

KibbleRegistryPolicyRevision kibble_storage_registry_policy(sqlite3 *db, KibbleRegistryPolicyTarget target,
                                                           void *context, KibbleStorageRead read);
KibbleRegistryPolicyRevision kibble_storage_write_registry_policy(sqlite3 *db, KibbleRegistryPolicyTarget target,
                                                                 KibbleStorageBytes expected,
                                                                 KibbleStorageBytes settings, void *context,
                                                                 KibbleStorageRead validate);
KibbleStorageStatus kibble_storage_forget_registry_policy(sqlite3 *db, KibbleStorageBytes principal,
                                                          KibbleStorageBytes identity);

enum {
    KIBBLE_CONVERSATION_SNAPSHOT = 0,
    KIBBLE_CONVERSATION_CLASSIFY = 1,
    KIBBLE_CONVERSATION_RESTORE = 2
};

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes kind;
    KibbleStorageOptionalBytes title;
    KibbleStorageOptionalBytes avatar;
    KibbleStorageOptionalTime last_activity;
    KibbleStorageOptionalTime mute_until;
    KibbleStorageBytes notification_level;
    KibbleStorageOptionalTime last_read;
    KibbleStorageOptionalTime marked_unread;
    KibbleStorageOptionalTime cleared_before;
    KibbleStorageOptionalTime latest_root;
    KibbleStorageOptionalBytes meeting;
    int64_t unread_count;
    int64_t member_count;
    bool has_member_count;
    bool has_unread;
    bool muted;
    bool threaded;
    bool replies_enabled;
    bool has_unread_thread;
} KibbleConversationSnapshot;

KibbleStorageStatus kibble_storage_write_conversation(sqlite3 *db, KibbleConversationSnapshot snapshot, uint8_t mode,
                                                      const KibbleStorageBytes *members, size_t count,
                                                      KibbleStorageEquivalentID equivalent);
KibbleStorageStatus kibble_storage_retain_conversations(sqlite3 *db, const KibbleStorageBytes *ids, size_t count);
KibbleStorageStatus kibble_storage_replace_membership(sqlite3 *db, KibbleStorageBytes conversation,
                                                      const KibbleStorageBytes *members, size_t count,
                                                      KibbleStorageEquivalentID equivalent);
KibbleStorageStatus kibble_storage_remove_conversation(sqlite3 *db, KibbleStorageBytes id,
                                                       KibbleStorageOptionalTime before);
KibbleStorageStatus kibble_storage_set_conversation_unread_mark(sqlite3 *db, KibbleStorageBytes id,
                                                               KibbleStorageOptionalTime at);
KibbleStorageStatus kibble_storage_set_conversation_notifications(sqlite3 *db, KibbleStorageBytes id,
                                                                 KibbleStorageOptionalBytes level,
                                                                 bool muted, bool has_muted,
                                                                 KibbleStorageOptionalTime mute_until);

enum {
    KIBBLE_MEMBER_PRESENCE = 1,
    KIBBLE_MEMBER_STATUS = 2,
    KIBBLE_MEMBER_CALENDAR = 3
};

typedef struct {
    KibbleStorageBytes id;
    KibbleStorageBytes kind;
    KibbleStorageOptionalBytes name;
    KibbleStorageOptionalBytes email;
    KibbleStorageOptionalBytes avatar;
    KibbleStorageOptionalBytes presence;
    KibbleStorageOptionalTime dnd_until;
    KibbleStorageOptionalBytes status;
    KibbleStorageOptionalBytes calendar;
} KibbleMemberSnapshot;

KibbleStorageStatus kibble_storage_upsert_member(sqlite3 *db, KibbleMemberSnapshot snapshot);
KibbleStorageStatus kibble_storage_set_member_claim(sqlite3 *db, KibbleStorageBytes id, uint8_t kind,
                                                    KibbleStorageOptionalBytes value,
                                                    KibbleStorageOptionalTime dnd_until);

#endif
