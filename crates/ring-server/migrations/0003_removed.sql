-- Somebody on the call took them off it (`POST /v1/calls/{ringid}/remove`). They come back only through
-- a new invitation, and it is set until then. A ring-server from before this leaves it alone.
ALTER TABLE participants ADD COLUMN removed BOOLEAN NOT NULL DEFAULT FALSE;
