-- Include existing registrations and per-zoom statistics in future dumps.
SELECT pg_catalog.pg_extension_config_dump('public.geometry_pyramid_catalog', '');
SELECT pg_catalog.pg_extension_config_dump('public.geometry_pyramid_stats', '');
