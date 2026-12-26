-- The SQLite database's migration 6, for a copy of a database that is still at version 5.

-- The Accounts server that issued this sign-in. NULL is from before this column, when it was
-- always Team of Silicons' own.
ALTER TABLE sessions ADD COLUMN accounts_backend TEXT;
ALTER TABLE sessions ADD COLUMN other_accounts INTEGER NOT NULL DEFAULT 0;

-- Uploaded profile photos moved with Accounts' backend.
UPDATE accounts
   SET pfp_url = 'https://backend.accounts.teamofsilicons.com/v1/photos/'
                 || substr(pfp_url, length('https://accounts.teamofsilicons.com/v1/photos/') + 1)
 WHERE substr(pfp_url, 1, length('https://accounts.teamofsilicons.com/v1/photos/'))
       = 'https://accounts.teamofsilicons.com/v1/photos/';

PRAGMA user_version = 6;
