-- What a finished piece of work still leaves for a person (the developer says so when it could not do all of the ticket):
-- the change is merged, but the issue stays open until a person closes it.
ALTER TABLE tickets ADD COLUMN IF NOT EXISTS remaining text;
