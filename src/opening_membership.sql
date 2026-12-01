-- Immutable content identities allow staged and archived references to remain
-- indexed. Only an active, published line can support a current reply.
CREATE TABLE opening_reply_line (
    card TEXT NOT NULL,
    line TEXT NOT NULL,
    PRIMARY KEY(card,line)
) WITHOUT ROWID, STRICT;
