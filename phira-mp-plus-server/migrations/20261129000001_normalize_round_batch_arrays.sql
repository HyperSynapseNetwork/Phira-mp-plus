-- Normalize legacy mp_round_player_data batch columns that were written as a
-- bare JSONB object by the pre-array upsert. The buggy code merged object keys,
-- so only the last batch survives; wrapping it in an array at least restores a
-- valid shape for jsonb_array_elements readers.
UPDATE mp_round_player_data
SET touch_batches = jsonb_build_array(touch_batches)
WHERE jsonb_typeof(touch_batches) = 'object';

UPDATE mp_round_player_data
SET judge_batches = jsonb_build_array(judge_batches)
WHERE jsonb_typeof(judge_batches) = 'object';
