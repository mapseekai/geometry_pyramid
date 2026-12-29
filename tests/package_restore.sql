-- Run with psql in the destination database after pg_restore completes.
DO $$ BEGIN
    IF NOT EXISTS (
        SELECT FROM public.geometry_pyramid_catalog c
        JOIN gp_upgrade_tiles.expected e
          ON c.source_rel::oid<>e.source_oid AND c.storage_rel::oid<>e.storage_oid
        WHERE c.pyramid_name='gp_upgrade'
          AND c.source_rel='gp_upgrade_source.points'::regclass
          AND c.storage_rel='gp_upgrade_tiles._gp_tiles_gp_upgrade'::regclass
    ) THEN
        RAISE EXCEPTION 'restored source or tile binding did not resolve to its new OID';
    END IF;
    IF (SELECT tile_count FROM ST_Pyramids() WHERE name='gp_upgrade') IS DISTINCT FROM 2
       OR EXISTS (SELECT FROM gp_upgrade_tiles.expected e
                  WHERE ST_Tile('gp_upgrade',e.z,e.x,e.y) IS DISTINCT FROM e.mvt)
       OR NOT has_table_privilege('gp_upgrade_reader','gp_upgrade_tiles._gp_tiles_gp_upgrade','SELECT')
    THEN RAISE EXCEPTION 'restored tiles, statistics or grant differ'; END IF;
END $$;

DELETE FROM gp_upgrade_source.points WHERE id=1;
SELECT ST_UpdatePyramidByExtent('gp_upgrade',-11000000,9000000,-9000000,11000000,3857);
DO $$ BEGIN
    IF ST_Tile('gp_upgrade',1,0,0) IS NOT NULL OR ST_Tile('gp_upgrade',1,1,1) IS NULL
       OR (SELECT tile_count FROM ST_Pyramids() WHERE name='gp_upgrade') IS DISTINCT FROM 1
    THEN RAISE EXCEPTION 'refresh after restore failed'; END IF;
END $$;
SELECT ST_BuildPyramid('points','geom','id',
    '{"name":"gp_upgrade","sourceSRS":3857,"minZoom":1,"maxZoom":1,"attributes":["label"]}');
DO $$ BEGIN
    IF ST_Tile('gp_upgrade',1,1,1) IS DISTINCT FROM
       (SELECT mvt FROM gp_upgrade_tiles.expected WHERE x=1 AND y=1)
    THEN RAISE EXCEPTION 'rebuild after restore changed the surviving feature'; END IF;
END $$;
