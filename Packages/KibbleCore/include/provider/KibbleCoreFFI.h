#ifndef KIBBLE_CORE_FFI_H
#define KIBBLE_CORE_FFI_H

#include <stddef.h>
#include <stdbool.h>
#include <stdint.h>

enum {
    KIBBLE_FRAME_INCOMPLETE = 0,
    KIBBLE_FRAME_COMPLETE = 1,
    KIBBLE_FRAME_MALFORMED_LENGTH = 2,
    KIBBLE_FRAME_LENGTH_TOO_LARGE = 3,
    KIBBLE_FRAME_INVALID_PAYLOAD = 4,
};

typedef struct {
    uint32_t status;
    size_t payload_start;
    size_t end;
} KibbleFrameResult;

// The input buffer is borrowed for the call. Complete frames return the
// half-open payload range and consume through `end`. Length errors put the
// end of the offending prefix in `end`. Other outcomes consume no bytes.
KibbleFrameResult kibble_webchannel_inspect(const uint8_t *input, size_t len);

typedef struct {
    uint64_t number;
    uint64_t varint;
    size_t payload_start;
    size_t end;
    uint8_t wire_type;
} KibbleProtoField;

typedef struct {
    uint64_t value;
    size_t end;
} KibbleProtoVarint;

// Both calls borrow the supplied bytes. An end of zero signals malformed or
// missing data. Field offsets are relative to the start of the supplied bytes.
KibbleProtoField kibble_proto_field(const uint8_t *input, size_t len);
KibbleProtoVarint kibble_proto_varint(const uint8_t *input, size_t len);

// Borrowed only during a call. All output slices and callback records must be
// consumed synchronously. Receive bounds and transaction matching live in Rust.
typedef struct {
    const uint8_t *data;
    size_t len;
} KibbleMeetSlice;

typedef struct {
    uint64_t value;
    bool present;
} KibbleMeetOptionalNumber;

enum {
    KIBBLE_MEET_OK = 0, KIBBLE_MEET_MALFORMED = 1,
    KIBBLE_MEET_INVALID_IDENTIFIER = 2, KIBBLE_MEET_REJECTED = 3,
};
enum {
    KIBBLE_MEET_WRITE_REACTION = 0, KIBBLE_MEET_WRITE_CHAT = 1,
    KIBBLE_MEET_WRITE_PIN = 2, KIBBLE_MEET_WRITE_SUBSCRIBE = 3,
    KIBBLE_MEET_WRITE_CAPTION_CONFIG = 4, KIBBLE_MEET_WRITE_CAPTION_DISABLE = 5,
};
enum {
    KIBBLE_MEET_CAPTION = 0, KIBBLE_MEET_CAPTION_DELETE = 1, KIBBLE_MEET_CAPTION_SETTINGS = 2,
};

typedef struct {
    uint64_t provider_status;
    uint8_t status;
    KibbleMeetOptionalNumber create_type;
    KibbleMeetOptionalNumber create_recipient;
    KibbleMeetOptionalNumber create_revision;
    bool matched;
    bool has_create;
    size_t create_start;
    size_t create_len;
} KibbleMeetChatReply;

typedef struct {
    KibbleMeetOptionalNumber revision;
    uint8_t status;
} KibbleMeetPinReply;

typedef struct {
    bool public_text;
    bool waiting_text;
    KibbleMeetOptionalNumber pin;
    KibbleMeetOptionalNumber seconds;
    uint64_t nanos;
} KibbleMeetMessageFacts;

typedef struct {
    uint64_t id;
    uint64_t version;
} KibbleMeetCaptionResource;

typedef struct {
    KibbleMeetCaptionResource resource;
    KibbleMeetSlice text;
    KibbleMeetSlice speaker;
    KibbleMeetSlice display_language;
    KibbleMeetSlice spoken_language;
    int32_t speaker_number;
    bool is_final;
    uint8_t kind;
} KibbleMeetCaptionUpdate;

typedef void (*KibbleMeetAppend)(void *, const uint8_t *, size_t);
typedef void (*KibbleMeetReactionVisitor)(void *, KibbleMeetSlice, KibbleMeetSlice, KibbleMeetSlice);
typedef void (*KibbleMeetCaptionVisitor)(void *, const KibbleMeetCaptionUpdate *);
typedef void (*KibbleMeetLanguageVisitor)(void *, KibbleMeetSlice, KibbleMeetSlice);

uint8_t kibble_meet_write_frame(uint8_t kind, uint64_t sequence, bool option,
    KibbleMeetSlice first, KibbleMeetSlice second, void *context, KibbleMeetAppend append);
uint8_t kibble_meet_reactions(KibbleMeetSlice input, void *context, KibbleMeetReactionVisitor visit);
bool kibble_meet_chat_matches(KibbleMeetSlice input, uint64_t sequence);
KibbleMeetChatReply kibble_meet_chat_read(KibbleMeetSlice input, uint64_t sequence, bool waiting_room);
KibbleMeetPinReply kibble_meet_chat_pin(KibbleMeetSlice input, uint64_t sequence, KibbleMeetSlice name, bool pinned);
KibbleMeetMessageFacts kibble_meet_message_facts(KibbleMeetSlice input);
KibbleMeetOptionalNumber kibble_meet_caption_status(KibbleMeetSlice input, bool subscribe, uint64_t sequence);
uint8_t kibble_meet_caption_updates(KibbleMeetSlice input, void *context, KibbleMeetCaptionVisitor visit);
// A missing result signals malformed input. A zero value signals no translation rows.
KibbleMeetOptionalNumber kibble_meet_caption_languages(KibbleMeetSlice input,
    uint64_t live, uint64_t alternate, uint64_t pairs, void *context, KibbleMeetLanguageVisitor visit);
bool kibble_meet_language_valid(KibbleMeetSlice input);
void kibble_meet_caption_acknowledge(const KibbleMeetCaptionResource *resources,
    size_t count, void *context, KibbleMeetAppend append);
void kibble_meet_caption_acknowledge_settings(const uint64_t *versions,
    size_t count, void *context, KibbleMeetAppend append);

// Media session negotiation returns a borrowed view of the already decoded body.
typedef struct {
    KibbleMeetSlice name;
    KibbleMeetSlice server_configuration;
} KibbleMeetMediaSession;

enum {
    KIBBLE_MEET_MEDIA_CONFIGURATION = 1, KIBBLE_MEET_MEDIA_CHANNEL_LIST = 2,
    KIBBLE_MEET_MEDIA_DESCRIPTOR = 3, KIBBLE_MEET_MEDIA_AMBIGUOUS = 4,
    KIBBLE_MEET_MEDIA_MISSING_IDENTIFIER = 5, KIBBLE_MEET_MEDIA_IDENTIFIER = 6,
    KIBBLE_MEET_MEDIA_ORDERING = 7, KIBBLE_MEET_MEDIA_RELIABILITY = 8,
    KIBBLE_MEET_MEDIA_RELIABILITY_ENCODING = 9, KIBBLE_MEET_MEDIA_RELIABILITY_LIMIT = 10,
    KIBBLE_MEET_MEDIA_COMPRESSION = 11,
};

enum {
    KIBBLE_MEET_MEDIA_RELIABLE = 0, KIBBLE_MEET_MEDIA_PACKET_LIFETIME = 1,
    KIBBLE_MEET_MEDIA_RETRANSMITS = 2,
};

typedef struct {
    uint16_t id;
    uint16_t limit;
    uint8_t reliability;
    bool present;
    bool ordered;
    bool gzip;
} KibbleMeetMediaChannel;

typedef struct {
    KibbleMeetMediaChannel channel;
    uint8_t failure;
} KibbleMeetMediaControl;

typedef struct {
    KibbleMeetMediaChannel reactions;
    KibbleMeetMediaChannel messages;
    KibbleMeetMediaChannel captions;
    uint8_t failure;
} KibbleMeetMediaActivities;

typedef struct {
    KibbleMeetSlice session;
    KibbleMeetSlice conference;
    KibbleMeetSlice stream;
} KibbleMeetAudioIdentity;

typedef struct {
    uint64_t request;
    uint32_t ssrc;
    bool registration;
    bool muted;
} KibbleMeetAudioCommand;

typedef struct {
    uint8_t status;
    bool echo;
} KibbleMeetAudioConfirmation;

uint8_t kibble_meet_media_write(KibbleMeetSlice input, void *context, KibbleMeetAppend append);
KibbleMeetMediaSession kibble_meet_media_read(KibbleMeetSlice input);
void kibble_meet_media_activity_offers(bool gzip_captions, void *context, KibbleMeetAppend append);
KibbleMeetMediaControl kibble_meet_media_control(KibbleMeetSlice input);
KibbleMeetMediaActivities kibble_meet_media_activities(KibbleMeetSlice input, bool gzip_captions);
uint8_t kibble_meet_audio_write(KibbleMeetAudioIdentity identity, KibbleMeetAudioCommand command,
    KibbleMeetSlice request_header, void *context, KibbleMeetAppend append);
KibbleMeetAudioConfirmation kibble_meet_audio_confirm(KibbleMeetSlice input,
    KibbleMeetAudioIdentity identity, KibbleMeetAudioCommand command);
bool kibble_meet_audio_matches(KibbleMeetSlice input, uint64_t request);

enum {
    KIBBLE_CHANNEL_IDLE = 0, KIBBLE_CHANNEL_REGISTERING = 1,
    KIBBLE_CHANNEL_HANDSHAKING = 2, KIBBLE_CHANNEL_LISTENING = 3,
    KIBBLE_CHANNEL_REOPENING = 4, KIBBLE_CHANNEL_RECONNECTING = 5,
    KIBBLE_CHANNEL_FAILED = 6, KIBBLE_CHANNEL_CLOSED = 7,
};

enum {
    KIBBLE_CHANNEL_CONNECT = 0, KIBBLE_CHANNEL_REGISTERED = 1,
    KIBBLE_CHANNEL_STREAM_OPENED = 2, KIBBLE_CHANNEL_BODY_ENDED = 3,
    KIBBLE_CHANNEL_FAILURE = 4, KIBBLE_CHANNEL_RETRY = 5, KIBBLE_CHANNEL_DISCONNECT = 6,
};

enum {
    KIBBLE_CHANNEL_HEADER_MISSING = 0, KIBBLE_CHANNEL_HEADER_INVALID = 1,
    KIBBLE_CHANNEL_SESSION_CONTINUES = 2, KIBBLE_CHANNEL_SESSION_NEW = 3,
};

enum {
    KIBBLE_CHANNEL_HTTP_STATUS = 1, KIBBLE_CHANNEL_SERVER_CLOSE = 2,
    KIBBLE_CHANNEL_SERVER_STOP = 3, KIBBLE_CHANNEL_MISSING_SID = 4,
    KIBBLE_CHANNEL_MALFORMED = 5, KIBBLE_CHANNEL_TRANSPORT = 6, KIBBLE_CHANNEL_OFFLINE = 7,
};

enum {
    KIBBLE_CHANNEL_DATA = 0, KIBBLE_CHANNEL_CLOSE_CONTROL = 1, KIBBLE_CHANNEL_STOP_CONTROL = 2,
};

enum {
    KIBBLE_CHANNEL_NO_EFFECT = 0, KIBBLE_CHANNEL_REGISTER = 1, KIBBLE_CHANNEL_HANDSHAKE = 2,
    KIBBLE_CHANNEL_INITIAL_PING = 3, KIBBLE_CHANNEL_REOPEN = 4, KIBBLE_CHANNEL_RECONNECT = 5,
    KIBBLE_CHANNEL_WAIT_FOR_NETWORK = 6, KIBBLE_CHANNEL_TERMINATE = 7, KIBBLE_CHANNEL_FINISH = 8,
};

typedef struct {
    int64_t aid;
    int64_t attempt;
    uint8_t phase;
} KibbleChannelSnapshot;

typedef struct {
    int64_t status;
    uint8_t kind;
} KibbleChannelFailureFacts;

typedef struct {
    KibbleChannelFailureFacts failure;
    uint8_t tag;
    uint8_t identity;
} KibbleChannelCommand;

typedef struct {
    int64_t aid;
    uint8_t control;
} KibbleChannelEntry;

typedef struct {
    KibbleChannelSnapshot state;
    KibbleChannelFailureFacts failure;
    size_t delivered;
    uint8_t effect;
    uint8_t reset_framing;
} KibbleChannelDecision;

KibbleChannelDecision kibble_channel_advance(KibbleChannelSnapshot state, KibbleChannelCommand command);
uint8_t kibble_channel_can_recover(KibbleChannelFailureFacts failure);
// The array is borrowed during the call. Deliver its prefix before the returned lifecycle effect.
KibbleChannelDecision kibble_channel_receive(KibbleChannelSnapshot state, const KibbleChannelEntry *entries,
                                            size_t count);

enum {
    KIBBLE_CHANNEL_JSON_OK = 0,
    KIBBLE_CHANNEL_JSON_REQUIRES_CODEC = 1,
    KIBBLE_CHANNEL_JSON_NOT_ARRAY = 2,
    KIBBLE_CHANNEL_JSON_MALFORMED_ARRAY = 3,
    KIBBLE_CHANNEL_JSON_NON_INTEGER_AID = 4,
    KIBBLE_CHANNEL_JSON_MISSING_SESSION = 5,
};

typedef struct {
    size_t index;
    size_t start;
    size_t end;
    uint8_t status;
    uint8_t escaped;
} KibbleChannelJSONOutcome;

typedef struct {
    int64_t aid;
    size_t aid_start;
    size_t aid_end;
    size_t payload_start;
    size_t payload_end;
} KibbleChannelJSONEntry;

// Ranges refer to the original input. If aid_end is nonzero, decode the
// original numeric token instead of using aid. Entries are provisional until success.
typedef void (*KibbleReadChannelJSONEntry)(void *, KibbleChannelJSONEntry);
KibbleChannelJSONOutcome kibble_channel_json_arrays(const uint8_t *input, size_t len, void *context,
                                                   KibbleReadChannelJSONEntry read);
KibbleChannelJSONOutcome kibble_channel_json_session(const uint8_t *input, size_t len);

enum {
    KIBBLE_CHANNEL_REQUEST_REGISTER = 0, KIBBLE_CHANNEL_REQUEST_HANDSHAKE = 1,
    KIBBLE_CHANNEL_REQUEST_ACKNOWLEDGE = 2, KIBBLE_CHANNEL_REQUEST_REOPEN = 3,
    KIBBLE_CHANNEL_REQUEST_PING = 4, KIBBLE_CHANNEL_REQUEST_SUBSCRIBE = 5,
};

enum {
    KIBBLE_CHANNEL_REQUEST_PATH = 0, KIBBLE_CHANNEL_REQUEST_LABEL = 1,
    KIBBLE_CHANNEL_REQUEST_CONTENT_TYPE = 2, KIBBLE_CHANNEL_REQUEST_QUERY = 3,
    KIBBLE_CHANNEL_REQUEST_BODY = 4,
};

typedef struct {
    const uint8_t *bytes;
    size_t len;
} KibbleChannelRequestText;

typedef struct {
    KibbleChannelRequestText sid;
    KibbleChannelRequestText value; // Cache-buster or serialized subscription event.
    int64_t aid;
    int64_t rid;
    int64_t offset;
    uint8_t kind;
    bool active;
} KibbleChannelRequestFields;

// The callback borrows each segment for its duration. Query and body may be
// split over multiple callbacks. Requests with a body use POST.
typedef void (*KibbleAppendChannelRequest)(void *, uint8_t, const uint8_t *, size_t);
bool kibble_channel_write_request(const KibbleChannelRequestFields *fields, void *context,
                                  KibbleAppendChannelRequest append);

// Buffer and callback segments are valid only for the synchronous call.
typedef void (*KibbleAppendAPIQuery)(void *, const uint8_t *, size_t);
bool kibble_api_write_query(int64_t counter, const uint8_t *key, size_t len, void *context,
                            KibbleAppendAPIQuery append);
bool kibble_api_looks_base64(const uint8_t *bytes, size_t len);

typedef struct {
    KibbleMeetSlice audio;
    KibbleMeetSlice data_mid;
    uint8_t status;
} KibbleMeetRTCOffer;

enum {
    KIBBLE_MEET_RTC_CONFIGURATION = 1,
    KIBBLE_MEET_RTC_DTLS = 2,
    KIBBLE_MEET_RTC_ICE = 3,
    KIBBLE_MEET_RTC_CODECS = 4,
    KIBBLE_MEET_RTC_EXTENSIONS = 5,
    KIBBLE_MEET_RTC_CANDIDATES = 6,
    KIBBLE_MEET_RTC_VIDEO_MALFORMED = 7,
};

// The offer borrows both returned ranges from sdp. Output segments are
// provisional until a success status and must be consumed before returning.
KibbleMeetRTCOffer kibble_meet_rtc_offer(KibbleMeetSlice sdp, uint8_t suite, bool collections,
    bool stream_control, void *context, KibbleMeetAppend append);
uint8_t kibble_meet_rtc_answer(KibbleMeetSlice sdp, bool collections, KibbleMeetSlice server,
    void *context, KibbleMeetAppend append);
bool kibble_meet_rtc_credential(KibbleMeetSlice input, size_t minimum);

typedef struct {
    uint32_t primary;
    uint32_t retransmission;
} KibbleMeetRTCVideoSource;

typedef struct {
    KibbleMeetRTCVideoSource source;
    uint8_t receiving_capacity;
    uint8_t status;
} KibbleMeetRTCVideoOffer;

// The two writers receive the projected audio SDP and the video configuration,
// respectively. A zero primary and retransmission leave a receive slot empty.
KibbleMeetRTCVideoOffer kibble_meet_rtc_video_offer(KibbleMeetSlice sdp,
    void *audio, void *video, KibbleMeetAppend append);
uint8_t kibble_meet_rtc_video_answer(KibbleMeetSlice sdp, KibbleMeetSlice audio, KibbleMeetSlice server,
    const KibbleMeetRTCVideoSource *sources, size_t count, void *context, KibbleMeetAppend append);

typedef struct {
    KibbleMeetSlice session;
    KibbleMeetSlice conference;
} KibbleMeetVideoContext;

enum {
    KIBBLE_MEET_VIDEO_REGISTER = 0, KIBBLE_MEET_VIDEO_MUTE = 1,
    KIBBLE_MEET_VIDEO_SEARCH = 2, KIBBLE_MEET_VIDEO_VIEW = 3,
};

typedef struct {
    uint64_t request;
    KibbleMeetRTCVideoSource source;
    KibbleMeetSlice descriptor;
    uint8_t kind;
    bool enabled;
} KibbleMeetVideoCommand;

typedef struct {
    KibbleMeetSlice id;
    KibbleMeetSlice descriptor;
    KibbleMeetSlice device;
    KibbleMeetRTCVideoSource source;
    bool muted;
    bool camera;
} KibbleMeetVideoRow;

typedef struct {
    KibbleMeetSlice device;
    uint32_t ssrc;
    bool mute_known;
    bool muted;
} KibbleMeetVideoDeviceAudio;

typedef struct {
    uint8_t status;
    bool mute_known;
    bool muted;
} KibbleMeetVideoAudioMute;

// Rows and byte segments are borrowed. Results are provisional until success.
typedef void (*KibbleMeetVisitVideo)(void *, const KibbleMeetVideoRow *);
typedef void (*KibbleMeetVisitDeviceAudio)(void *, const KibbleMeetVideoDeviceAudio *);
uint8_t kibble_meet_video_context(KibbleMeetVideoContext context);
void kibble_meet_video_identity(KibbleMeetVideoContext context, uint64_t direction,
    KibbleMeetSlice stream, void *output, KibbleMeetAppend append);
KibbleMeetRTCVideoSource kibble_meet_video_source_read(KibbleMeetSlice input);
uint8_t kibble_meet_video_source_write(KibbleMeetRTCVideoSource source, void *output, KibbleMeetAppend append);
uint8_t kibble_meet_video_write(KibbleMeetVideoContext context, KibbleMeetVideoCommand command,
    KibbleMeetSlice header, void *output, KibbleMeetAppend append);
uint8_t kibble_meet_video_confirm(KibbleMeetSlice input, KibbleMeetVideoContext context,
    KibbleMeetRTCVideoSource source, uint64_t request, bool muted, bool camera_present, bool camera);
uint8_t kibble_meet_video_confirm_view(KibbleMeetSlice input, KibbleMeetVideoContext context,
    KibbleMeetSlice descriptor, uint64_t request);
uint8_t kibble_meet_video_downstreams(KibbleMeetSlice input, KibbleMeetVideoContext context,
    uint64_t request, void *output, KibbleMeetVisitVideo visit);
uint8_t kibble_meet_video_device_audio(KibbleMeetSlice input, KibbleMeetVideoContext context,
    uint64_t request, void *output, KibbleMeetVisitDeviceAudio visit);
KibbleMeetVideoAudioMute kibble_meet_video_audio_mute(KibbleMeetSlice input,
    KibbleMeetVideoContext context, uint64_t request);
// Flags use bit 0 for mute and bit 1 for camera. An index equal to the length means none.
size_t kibble_meet_video_preferred(KibbleMeetSlice flags);

enum {
    KIBBLE_MEET_ACTIVITY_FULL = 0, KIBBLE_MEET_ACTIVITY_ROW = 1, KIBBLE_MEET_ACTIVITY_UNAVAILABLE = 2,
};
typedef struct {
    uint64_t field;
    uint64_t version;
    KibbleMeetSlice value;
    KibbleMeetSlice global_name;
    uint8_t kind;
} KibbleMeetActivityCollection;

typedef struct {
    KibbleMeetSlice name;
    bool accepting;
    bool anonymous;
} KibbleMeetActivitySeries;

typedef struct {
    KibbleMeetSlice session;
    KibbleMeetSlice language;
    uint8_t kind;
    uint8_t phase;
    uint8_t issue;
} KibbleMeetActivityArtifact;

typedef struct {
    bool present;
    bool attendance;
    bool chat_locked;
} KibbleMeetActivitySpace;

typedef struct {
    KibbleMeetSlice name;
    KibbleMeetSlice question;
    bool open;
    KibbleMeetOptionalNumber visible;
} KibbleMeetActivityPoll;

typedef struct {
    KibbleMeetSlice name;
    KibbleMeetSlice text;
    uint64_t votes;
    bool voted;
    bool answered;
} KibbleMeetActivityQuestion;

typedef struct {
    KibbleMeetSlice name;
    KibbleMeetSlice title;
    KibbleMeetSlice assigned_room;
} KibbleMeetActivityPerson;

typedef struct {
    KibbleMeetSlice name;
    KibbleMeetSlice title;
    KibbleMeetSlice code;
    bool open;
} KibbleMeetActivityRoom;

typedef struct {
    KibbleMeetSlice name;
    KibbleMeetSlice text;
    KibbleMeetSlice device;
    KibbleMeetOptionalNumber seconds;
    uint64_t nanos;
    KibbleMeetOptionalNumber pinned;
} KibbleMeetActivityMessage;

// Output rows and strings borrow the payload. A snapshot is provisional until success.
typedef void (*KibbleMeetVisitActivityCollection)(void *, const KibbleMeetActivityCollection *);
typedef void (*KibbleMeetVisitActivityArtifact)(void *, const KibbleMeetActivityArtifact *);
typedef void (*KibbleMeetVisitPollOption)(void *, KibbleMeetSlice, uint64_t, bool);
typedef void (*KibbleMeetVisitActivityRoom)(void *, const KibbleMeetActivityRoom *);
void kibble_meet_activity_sync(KibbleMeetSlice space, void *output, KibbleMeetAppend append);
uint8_t kibble_meet_activity_snapshot(KibbleMeetSlice input, KibbleMeetSlice space, bool isolate,
    void *output, KibbleMeetVisitActivityCollection visit);
bool kibble_meet_activity_global(KibbleMeetSlice name, uint64_t field);
bool kibble_meet_activity_room_name(KibbleMeetSlice name, KibbleMeetSlice space);
bool kibble_meet_activity_accepts_version(uint64_t current, uint64_t observed);
KibbleMeetOptionalNumber kibble_meet_activity_collection_version(KibbleMeetSlice input);
KibbleMeetActivitySeries kibble_meet_activity_series(KibbleMeetSlice input);
KibbleMeetActivitySpace kibble_meet_activity_space(KibbleMeetSlice input, void *output,
    KibbleMeetVisitActivityArtifact visit);
KibbleMeetSlice kibble_meet_activity_recording_language(KibbleMeetSlice input);
KibbleMeetActivityPoll kibble_meet_activity_poll(KibbleMeetSlice input, KibbleMeetSlice parent,
    void *output, KibbleMeetVisitPollOption visit);
KibbleMeetActivityQuestion kibble_meet_activity_question(KibbleMeetSlice input, KibbleMeetSlice parent);
KibbleMeetActivityPerson kibble_meet_activity_person(KibbleMeetSlice input);
uint64_t kibble_meet_activity_rooms(KibbleMeetSlice input, void *output, KibbleMeetVisitActivityRoom visit);
KibbleMeetActivityMessage kibble_meet_activity_public_message(KibbleMeetSlice input);

bool kibble_meet_activity_confirm(uint8_t rule, KibbleMeetSlice expectation, KibbleMeetSlice report);

// Optional booleans use 0 for unknown, 1 for false and 2 for true.
typedef struct {
    KibbleMeetSlice continuous_chat;
    uint8_t management;
    uint8_t reactions_locked;
    uint8_t chat;
    uint8_t chat_with_default;
    uint8_t screen;
    uint8_t microphone;
    uint8_t camera;
    uint8_t waiting_room;
    uint8_t joining_before_host;
    uint8_t join_requests;
    uint8_t preset;
    uint8_t presets;
    uint8_t saved_chat;
    uint8_t saved_chat_with_default;
    uint8_t saved_screen;
    uint8_t saved_joining_before_host;
    uint8_t saved_join_requests;
    uint8_t saved_preset;
} KibbleMeetHostPolicy;

typedef struct {
    bool chat;
    bool microphone;
    bool camera;
    bool screen;
} KibbleMeetHostPermissions;

typedef struct {
    uint64_t role;
    uint64_t denied;
    uint16_t unavailable;
    uint8_t active_preset;
    uint8_t available_presets;
    bool has_host_settings;
    bool management;
    bool can_remove;
    bool can_pin_everyone;
    bool waiting_room;
    bool joining_known;
    bool join_requests_known;
    bool chat_known;
    bool screen_known;
    bool microphone_known;
    bool camera_known;
    bool keep_hand;
    bool channels_known;
    bool messages;
    bool reactions;
    bool captions;
    bool chat_allowed;
    bool waiting_chat_allowed;
    bool reactions_locked;
    bool polls_accepting;
    bool questions_accepting;
    bool rooms_open;
    bool rooms_closing;
} KibbleMeetHostActionPolicy;

typedef struct {
    uint8_t displayed;
    uint8_t active_chat;
    uint8_t saved_chat;
    uint8_t saved_screen;
    uint8_t saved_joining;
    uint8_t saved_requests;
} KibbleMeetHostConfirmation;

typedef void (*KibbleMeetVisitHostAction)(void *, KibbleMeetSlice);
KibbleMeetHostPolicy kibble_meet_host_observe(KibbleMeetSlice input);
uint8_t kibble_meet_host_write(KibbleMeetSlice space, KibbleMeetSlice request,
    uint8_t setting, uint8_t preset, bool enabled, void *output, KibbleMeetAppend append);
bool kibble_meet_host_grant(bool existing, uint64_t version, uint64_t observed, bool enabled);
bool kibble_meet_host_role(bool existing, uint64_t version, uint64_t prior, uint64_t observed, uint64_t role);
KibbleMeetHostPermissions kibble_meet_host_permissions(uint64_t role, uint8_t chat, bool legacy_lock,
    uint8_t microphone, uint8_t camera, uint8_t screen);
uint8_t kibble_meet_host_admission(uint64_t role, bool available, bool management);
bool kibble_meet_host_can_admit(uint8_t scope, uint64_t state);
uint8_t kibble_meet_host_route(bool existing, uint64_t version, uint64_t observed, bool same);
void kibble_meet_host_before_snapshot(void *output, KibbleMeetVisitHostAction visit);
uint64_t kibble_meet_host_action_mask(KibbleMeetSlice name);
bool kibble_meet_host_actions(KibbleMeetHostActionPolicy input, void *output, KibbleMeetVisitHostAction visit);
bool kibble_meet_host_confirms(uint8_t setting, bool enabled, KibbleMeetHostConfirmation state);

#endif
