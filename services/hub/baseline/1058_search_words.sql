-- Search split every visible text into words on each query. The words are stored with the row now.
-- A tsvector holds under 1 MiB, and one larger text would refuse the write. Hyphenated words of four-byte letters take
-- about 8 bytes per character (compound plus parts), so a tenth of the limit leaves a margin.
-- shortcut: title and body share this many characters and the rest is not found; split long texts when that matters.
-- The 'russian' configuration stems Latin words with the English stemmer.
CREATE FUNCTION public.search_words(title text, body text) RETURNS tsvector
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN setweight(to_tsvector('pg_catalog.russian'::regconfig, left(title, 1048575 / 10)), 'A')
        || setweight(to_tsvector('pg_catalog.russian'::regconfig, left(body, greatest(1048575 / 10 - length(title), 0))), 'D');

ALTER TABLE public.tickets ADD COLUMN words tsvector
    GENERATED ALWAYS AS (public.search_words(summary, body)) STORED;
ALTER TABLE public.documents ADD COLUMN words tsvector
    GENERATED ALWAYS AS (public.search_words(title, body)) STORED;
