-- The columns of the SQLite database's migration 6, for a copy of a database that is still at
-- version 5. That migration also rewrote saved photo links. That part is left out: a saved link moves
-- as it is, and ring-server translates an old one when it reads it.

-- The Accounts server that issued this sign-in. NULL is from before this column, when it was
-- always Team of Silicons' own.
ALTER TABLE sessions ADD COLUMN accounts_backend TEXT;
ALTER TABLE sessions ADD COLUMN other_accounts INTEGER NOT NULL DEFAULT 0;

PRAGMA user_version = 6;
