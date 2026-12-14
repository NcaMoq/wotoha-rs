CREATE TRIGGER reject_conflicting_playback_insert
BEFORE INSERT ON playback_history
WHEN EXISTS (
    SELECT 1 FROM playback_history
    WHERE playback_id = NEW.playback_id
      AND payload_hash IS NOT NEW.payload_hash
)
BEGIN
    SELECT RAISE(ABORT, 'playback_id_payload_mismatch');
END;
