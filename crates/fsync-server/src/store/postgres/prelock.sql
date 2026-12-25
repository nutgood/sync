-- Take a retry's ordered locks in one statement, under one statement_timeout.
-- The caller sorts and deduplicates table intents separately from guard rows.
-- No transaction mutation or commit runs inside this function.
CREATE OR REPLACE FUNCTION fsync_prelock(keys bigint[], writes boolean[], guards boolean)
RETURNS boolean
LANGUAGE plpgsql STRICT SECURITY INVOKER
AS $body$
DECLARE
    k bigint;
BEGIN
    IF cardinality(keys) <> cardinality(writes) THEN
        RETURN false;
    END IF;
    FOR i IN 1..cardinality(keys) LOOP
        k := keys[i];
        IF NOT guards THEN
            IF writes[i] THEN
                PERFORM pg_advisory_xact_lock(k);
            ELSE
                PERFORM pg_advisory_xact_lock_shared(k);
            END IF;
        -- Hold a session gate until the requested row lock is granted.
        -- This keeps shared lockers from passing a queued writer. Release
        -- each gate before attempting the next slot. The caller discards
        -- the session on errors, including cancellation between calls.
        ELSIF writes[i] THEN
            PERFORM pg_advisory_lock(-k);
            PERFORM slot FROM fsync_guard WHERE slot = k FOR UPDATE;
            IF NOT FOUND OR NOT pg_advisory_unlock(-k) THEN
                RETURN false;
            END IF;
        ELSE
            PERFORM pg_advisory_lock_shared(-k);
            PERFORM slot FROM fsync_guard WHERE slot = k FOR SHARE;
            IF NOT FOUND OR NOT pg_advisory_unlock_shared(-k) THEN
                RETURN false;
            END IF;
        END IF;
    END LOOP;
    RETURN true;
END;
$body$;
