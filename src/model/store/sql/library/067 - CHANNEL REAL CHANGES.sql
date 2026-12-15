-- A channel's modified date moves only when one of its values really changes: the
-- trigger fired for every column an UPDATE named, so each playlist refresh, which
-- writes the same name and logo again, marked every channel as changed.
DROP TRIGGER IF EXISTS modified_channel;
CREATE TRIGGER IF NOT EXISTS modified_channel AFTER UPDATE OF name, tvg_id, logo, group_tag, channel_number, posterv ON channels
WHEN OLD.name IS NOT NEW.name
    OR OLD.tvg_id IS NOT NEW.tvg_id
    OR OLD.logo IS NOT NEW.logo
    OR OLD.group_tag IS NOT NEW.group_tag
    OR OLD.channel_number IS NOT NEW.channel_number
    OR OLD.posterv IS NOT NEW.posterv
BEGIN
    UPDATE channels SET modified = round((julianday('now') - 2440587.5)*86400.0 * 1000)
    WHERE id = NEW.id;
END;

-- A new logo URL is a new logo: its version goes up, so clients fetch it again.
CREATE TRIGGER IF NOT EXISTS channel_logo_changed AFTER UPDATE OF logo ON channels
WHEN OLD.logo IS NOT NEW.logo
BEGIN
    UPDATE channels SET posterv = ifnull(posterv, 0) + 1 WHERE id = NEW.id;
END;
