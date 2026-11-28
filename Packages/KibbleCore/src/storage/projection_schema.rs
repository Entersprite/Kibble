use super::schema::Migration;

// The deployed v1–v32 projection migrations, in their original order.
// Keep these compatible with ChatPersistence and leave applied migrations intact.
pub(super) const PROJECTION_MIGRATIONS: &[Migration; 32] = &[
    (b"v1", cr#"
CREATE TABLE "conversation" ("id" TEXT PRIMARY KEY NOT NULL, "kind" TEXT NOT NULL, "title" TEXT, "avatarURL" TEXT, "lastActivity" DATETIME, "unreadCount" INTEGER NOT NULL DEFAULT 0, "isMuted" BOOLEAN NOT NULL DEFAULT 0, "notificationLevel" TEXT NOT NULL, "isThreaded" BOOLEAN NOT NULL DEFAULT 0, "lastReadAt" DATETIME);
CREATE TABLE "member" ("id" TEXT PRIMARY KEY NOT NULL, "kind" TEXT NOT NULL, "displayName" TEXT, "email" TEXT, "avatarURL" TEXT, "presence" TEXT);
CREATE TABLE "conversationMember" ("conversationID" TEXT NOT NULL REFERENCES "conversation"("id") ON DELETE CASCADE, "memberID" TEXT NOT NULL, "position" INTEGER NOT NULL, PRIMARY KEY ("conversationID", "memberID"));
CREATE TABLE "message" ("id" TEXT PRIMARY KEY NOT NULL, "conversationID" TEXT NOT NULL, "threadID" TEXT NOT NULL, "sender" TEXT NOT NULL, "text" TEXT NOT NULL, "createdAt" DATETIME NOT NULL, "editedAt" DATETIME, "isDeleted" BOOLEAN NOT NULL DEFAULT 0, "reactions" TEXT NOT NULL DEFAULT '[]', "attachments" TEXT NOT NULL DEFAULT '[]', "localID" TEXT);
CREATE INDEX "index_message_on_conversationID_createdAt" ON "message"("conversationID", "createdAt");
CREATE TABLE "typing" ("conversationID" TEXT NOT NULL, "memberID" TEXT NOT NULL, PRIMARY KEY ("conversationID", "memberID"));
CREATE TABLE "syncState" ("id" INTEGER PRIMARY KEY, "connectionState" TEXT NOT NULL, "lastError" TEXT, CHECK (id = 1));
INSERT INTO syncState (id, connectionState) VALUES (1, '{"type":"idle"}');
"#),
    (b"v2", cr#"
ALTER TABLE "syncState" ADD COLUMN "localMemberID" TEXT;
"#),
    (b"v3", cr#"
ALTER TABLE "conversation" ADD COLUMN "hasUnread" BOOLEAN NOT NULL DEFAULT 0;
"#),
    (b"v4", cr#"
ALTER TABLE "message" ADD COLUMN "mentions" TEXT NOT NULL DEFAULT '[]';
"#),
    (b"v5", cr#"
UPDATE message
SET createdAt = CAST(strftime('%s', createdAt) AS REAL)
    + CAST(substr(createdAt, 21, 3) AS REAL) / 1000.0
WHERE typeof(createdAt) = 'text';
UPDATE message
SET editedAt = CAST(strftime('%s', editedAt) AS REAL)
    + CAST(substr(editedAt, 21, 3) AS REAL) / 1000.0
WHERE typeof(editedAt) = 'text';
UPDATE conversation
SET lastActivity = CAST(strftime('%s', lastActivity) AS REAL)
    + CAST(substr(lastActivity, 21, 3) AS REAL) / 1000.0
WHERE typeof(lastActivity) = 'text';
UPDATE conversation
SET lastReadAt = CAST(strftime('%s', lastReadAt) AS REAL)
    + CAST(substr(lastReadAt, 21, 3) AS REAL) / 1000.0
WHERE typeof(lastReadAt) = 'text';
"#),
    (b"v6", cr#"
ALTER TABLE "conversation" ADD COLUMN "memberCount" INTEGER;
"#),
    (b"v7", cr#"
ALTER TABLE "syncState" ADD COLUMN "mentionBackfillRunning" BOOLEAN NOT NULL DEFAULT 0;
ALTER TABLE "syncState" ADD COLUMN "mentionBackfillFailed" INTEGER NOT NULL DEFAULT 0;
"#),
    (b"v8", cr#"
ALTER TABLE "member" ADD COLUMN "status" TEXT;
"#),
    (b"v9", cr#"
CREATE TABLE "emojiRecent" ("key" TEXT PRIMARY KEY NOT NULL, "emoji" TEXT NOT NULL, "customEmojiID" TEXT, "shortcode" TEXT, "imageToken" TEXT, "usedAt" DOUBLE NOT NULL, "uses" INTEGER NOT NULL DEFAULT 1);
"#),
    (b"v10", cr#"
ALTER TABLE "message" ADD COLUMN "links" TEXT NOT NULL DEFAULT '[]';
ALTER TABLE "message" ADD COLUMN "cards" TEXT NOT NULL DEFAULT '[]';
"#),
    (b"v11", cr#"
ALTER TABLE "member" ADD COLUMN "calendar" TEXT;
"#),
    (b"v12", cr#"
ALTER TABLE "syncState" ADD COLUMN "availability" TEXT;
"#),
    (b"v13", cr#"
ALTER TABLE "message" ADD COLUMN "isReply" BOOLEAN NOT NULL DEFAULT 0;
CREATE INDEX "index_message_on_conversationID_threadID" ON "message"("conversationID", "threadID");
ALTER TABLE "conversation" ADD COLUMN "repliesEnabled" BOOLEAN NOT NULL DEFAULT 0;
ALTER TABLE "conversation" ADD COLUMN "hasUnreadThread" BOOLEAN NOT NULL DEFAULT 0;
CREATE TABLE "thread" ("conversationID" TEXT NOT NULL, "id" TEXT NOT NULL, "messageCount" INTEGER, "unreadCount" INTEGER, "readPosition" DATETIME, "markedUnreadAt" DATETIME, "isFollowed" BOOLEAN, PRIMARY KEY ("conversationID", "id"));
"#),
    (b"v14", cr#"
CREATE TABLE "searchRecent" ("text" TEXT PRIMARY KEY NOT NULL, "usedAt" DOUBLE NOT NULL);
"#),
    (b"v15", cr#"
ALTER TABLE "conversation" ADD COLUMN "markedUnreadAt" DOUBLE;
ALTER TABLE "conversation" ADD COLUMN "historyClearedBefore" DOUBLE;
CREATE TABLE "conversationActionState" ("id" TEXT PRIMARY KEY NOT NULL, "isRemoved" BOOLEAN NOT NULL DEFAULT 0, "historyClearedBefore" DOUBLE);
"#),
    (b"v16", cr#"
ALTER TABLE "conversation" ADD COLUMN "latestMainMessageAt" DOUBLE;
ALTER TABLE "conversationActionState" ADD COLUMN "removedThrough" DOUBLE;
UPDATE conversationActionState SET removedThrough = (
    SELECT MAX(cutoff) FROM (
        SELECT historyClearedBefore AS cutoff FROM conversationActionState AS state
            WHERE state.id = conversationActionState.id
        UNION ALL SELECT createdAt AS cutoff FROM message
            WHERE conversationID = conversationActionState.id AND isReply = 0
        UNION ALL SELECT lastActivity AS cutoff FROM conversation
            WHERE id = conversationActionState.id
    )
) WHERE isRemoved = 1;
"#),
    (b"v17", cr#"
CREATE TABLE "activityTyping" ("conversationID" TEXT NOT NULL, "threadID" TEXT NOT NULL, "memberID" TEXT NOT NULL, "version" INTEGER, "isTyping" BOOLEAN NOT NULL, PRIMARY KEY ("conversationID", "threadID", "memberID"));
CREATE TABLE "receiptAvailability" ("conversationID" TEXT PRIMARY KEY NOT NULL, "enabled" BOOLEAN NOT NULL);
CREATE TABLE "readReceipt" ("conversationID" TEXT NOT NULL, "memberID" TEXT NOT NULL, "positionMicros" INTEGER NOT NULL, PRIMARY KEY ("conversationID", "memberID"));
"#),
    (b"v18", cr#"
ALTER TABLE "conversation" ADD COLUMN "meeting" TEXT;
"#),
    (b"v19", cr#"
ALTER TABLE "syncState" ADD COLUMN "meetingMetadataLoading" BOOLEAN NOT NULL DEFAULT 0;
"#),
    (b"v20", cr#"
CREATE TABLE "messageDelivery" ("messageID" TEXT PRIMARY KEY NOT NULL REFERENCES "message"("id") ON DELETE CASCADE, "localID" TEXT NOT NULL, "state" TEXT NOT NULL);
"#),
    (b"v21", cr#"
ALTER TABLE "message" ADD COLUMN "replicaHistoryEpoch" INTEGER NOT NULL DEFAULT 0;
CREATE TABLE "replicaHistory" ("id" INTEGER PRIMARY KEY, "epoch" INTEGER NOT NULL);
INSERT INTO replicaHistory (id, epoch) VALUES (1, 0);
CREATE INDEX "message_conversation_epoch_created" ON "message"("conversationID", "replicaHistoryEpoch", "createdAt", "id");
CREATE VIEW currentMessage AS
SELECT message.* FROM message
WHERE replicaHistoryEpoch = (SELECT epoch FROM replicaHistory WHERE id = 1)
UNION ALL
SELECT message.* FROM messageDelivery
JOIN message ON message.id = messageDelivery.messageID
WHERE message.replicaHistoryEpoch <> (SELECT epoch FROM replicaHistory WHERE id = 1);
"#),
    (b"v22", cr#"
ALTER TABLE "message" ADD COLUMN "callStatus" TEXT;
"#),
    (b"v23", cr#"
CREATE TABLE "composerDraft" ("payload" BLOB NOT NULL);
"#),
    (b"v24", cr#"
ALTER TABLE "message" ADD COLUMN "content" TEXT;
"#),
    (b"v25", cr#"
CREATE TABLE "resourceSync" ("key" TEXT PRIMARY KEY NOT NULL, "value" TEXT NOT NULL);
"#),
    (b"v26", cr#"
ALTER TABLE "member" ADD COLUMN "doNotDisturbUntil" DOUBLE;
"#),
    (b"v27", cr#"
ALTER TABLE "message" ADD COLUMN "callMetadata" TEXT;
CREATE INDEX messageCallHistory ON message(createdAt DESC, id DESC)
WHERE callStatus IS NOT NULL AND isDeleted = 0;
"#),
    (b"v28", cr#"
CREATE TABLE "messagePinRevision" ("conversationID" TEXT PRIMARY KEY NOT NULL REFERENCES "conversation"("id") ON DELETE CASCADE, "revision" INTEGER NOT NULL);
ALTER TABLE "message" ADD COLUMN "activity" TEXT;
"#),
    (b"v29", cr#"
CREATE TABLE "messagePins" ("conversationID" TEXT PRIMARY KEY NOT NULL REFERENCES "conversation"("id") ON DELETE CASCADE, "value" TEXT NOT NULL);
"#),
    (b"v30", cr#"
ALTER TABLE "conversation" ADD COLUMN "notificationMuteUntil" DOUBLE;
"#),
    (b"v31", cr#"
CREATE TABLE "unreadInboxRead" ("messageID" TEXT PRIMARY KEY NOT NULL REFERENCES "message"("id") ON DELETE CASCADE, "conversationID" TEXT NOT NULL, "threadID" TEXT, "createdAt" DOUBLE NOT NULL);
CREATE INDEX "index_unreadInboxRead_on_conversationID_threadID_createdAt" ON "unreadInboxRead"("conversationID", "threadID", "createdAt");
CREATE TRIGGER reconcileUnreadInboxConversation
AFTER UPDATE OF lastReadAt, markedUnreadAt ON conversation
WHEN NEW.lastReadAt IS NOT OLD.lastReadAt OR NEW.markedUnreadAt IS NOT OLD.markedUnreadAt
BEGIN
    DELETE FROM unreadInboxRead WHERE conversationID = NEW.id AND threadID IS NULL AND (
        (NEW.markedUnreadAt IS NULL AND createdAt <= NEW.lastReadAt)
        OR (NEW.markedUnreadAt IS NOT OLD.markedUnreadAt AND createdAt >= NEW.markedUnreadAt)
        OR (NEW.lastReadAt < OLD.lastReadAt AND createdAt > NEW.lastReadAt)
    );
END;
CREATE TRIGGER reconcileUnreadInboxThread
AFTER UPDATE OF readPosition, markedUnreadAt ON thread
WHEN NEW.readPosition IS NOT OLD.readPosition OR NEW.markedUnreadAt IS NOT OLD.markedUnreadAt
BEGIN
    DELETE FROM unreadInboxRead WHERE conversationID = NEW.conversationID AND threadID = NEW.id AND (
        (NEW.markedUnreadAt IS NULL AND createdAt <= NEW.readPosition)
        OR (NEW.markedUnreadAt IS NOT OLD.markedUnreadAt AND createdAt >= NEW.markedUnreadAt)
    );
END;
"#),
    (b"v32", cr#"
CREATE TABLE unreadBulkRead (
    conversationID TEXT NOT NULL PRIMARY KEY REFERENCES conversation(id) ON DELETE CASCADE,
    mainAt REAL, repliesAt REAL, pendingMainAt REAL, pendingRepliesAt REAL, confirmedMainAt REAL
);
CREATE TABLE unreadBulkReopenedThread (
    conversationID TEXT NOT NULL REFERENCES unreadBulkRead(conversationID) ON DELETE CASCADE,
    threadID TEXT NOT NULL,
    PRIMARY KEY (conversationID, threadID)
);
CREATE TRIGGER reopenBulkConversation AFTER UPDATE OF markedUnreadAt ON conversation
WHEN NEW.markedUnreadAt IS NOT NULL AND NEW.markedUnreadAt IS NOT OLD.markedUnreadAt
BEGIN
    UPDATE unreadBulkRead SET mainAt = NULL, pendingMainAt = NULL, confirmedMainAt = NULL
    WHERE conversationID = NEW.id;
END;
CREATE TRIGGER reopenBulkThread AFTER UPDATE OF markedUnreadAt ON thread
WHEN NEW.markedUnreadAt IS NOT NULL AND NEW.markedUnreadAt IS NOT OLD.markedUnreadAt
BEGIN
    INSERT OR IGNORE INTO unreadBulkReopenedThread
        SELECT conversationID, NEW.id FROM unreadBulkRead
        WHERE conversationID = NEW.conversationID AND repliesAt IS NOT NULL;
END;
CREATE TRIGGER confirmBulkConversation AFTER UPDATE OF lastReadAt ON conversation
WHEN NEW.lastReadAt IS NOT NULL AND NEW.markedUnreadAt IS NULL
BEGIN
    UPDATE unreadBulkRead SET pendingMainAt = NULL, confirmedMainAt = NULL
    WHERE conversationID = NEW.id AND pendingMainAt IS NOT NULL AND (
        NEW.lastReadAt >= pendingMainAt OR (NEW.hasUnread = 0 AND NEW.unreadCount = 0)
    );
END;
CREATE TRIGGER confirmBulkThreads AFTER UPDATE OF hasUnreadThread ON conversation
WHEN NEW.hasUnreadThread = 0 AND OLD.hasUnreadThread = 1
BEGIN
    UPDATE unreadBulkRead SET pendingRepliesAt = NULL
    WHERE conversationID = NEW.id AND pendingRepliesAt IS NOT NULL;
END;
"#),
];
