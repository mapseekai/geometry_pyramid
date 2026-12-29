#!/usr/bin/env python3
"""Verify a real release bundle in a disposable PostgreSQL installation.

The selected PostgreSQL installation must be dedicated to this test: its extension
files are replaced first by each historical baseline and then by the candidate bundle.
Database data is created in a separate temporary cluster and removed afterwards.
"""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import socket
import subprocess
import tarfile
import tempfile
import time
import uuid
import zipfile

TESTS = Path(__file__).resolve().parent


@contextmanager
def cluster_directory():
    if os.name == "nt":
        # tempfile.mkdtemp uses mode 0700, which recent CPython versions map
        # to a protected Windows DACL. PostgreSQL initdb deliberately drops
        # administrator SIDs, so that child cannot traverse the private DACL.
        # A new directory in the runner-owned temp area inherits its normal
        # ACL; keep PostgreSQL's restricted-token behavior unchanged.
        parent = Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir()))
        directory = parent / f"gp-smoke-{uuid.uuid4().hex}"
        directory.mkdir(mode=0o755)
        try:
            yield directory
        finally:
            shutil.rmtree(directory)
    else:
        # A short socket path also fits macOS's 104-byte Unix socket limit.
        with tempfile.TemporaryDirectory(prefix="gp-smoke-", dir="/tmp") as directory:
            yield Path(directory)


def command(args, env=None):
    print("+", " ".join(map(str, args)), flush=True)
    subprocess.run(list(map(str, args)), env=env, check=True)


def pg_value(pg_config, option):
    return subprocess.check_output([str(pg_config), option], text=True).strip()


def unpack(archive, destination):
    if archive.name.endswith(".zip"):
        with zipfile.ZipFile(archive) as source:
            for name in source.namelist():
                relative = Path(name)
                if relative.is_absolute() or ".." in relative.parts or "\\" in name:
                    raise ValueError("Unsafe archive member")
            source.extractall(destination)
    else:
        with tarfile.open(archive, "r:gz") as source:
            source.extractall(destination, filter="data")
    roots = list(destination.iterdir())
    if len(roots) != 1 or not roots[0].is_dir():
        raise ValueError("Release bundle must contain one top-level directory")
    return roots[0]


def atomic_copy(source, destination):
    descriptor, name = tempfile.mkstemp(prefix=".gp-smoke-", dir=destination.parent)
    os.close(descriptor)
    temporary = Path(name)
    try:
        shutil.copyfile(source, temporary)
        temporary.chmod(0o644)
        os.replace(temporary, destination)
    finally:
        temporary.unlink(missing_ok=True)


def install_legacy(staging, library_dir, extension_dir, suffix, baseline_version):
    if os.name == "nt":
        source_library = staging / "lib"
        source_extensions = staging / "share/extension"
    else:
        source_library = staging / str(library_dir).lstrip("/")
        source_extensions = staging / str(extension_dir).lstrip("/")
    # Remove candidate artifacts left by cargo pgrx test. Fresh/upgrade checks
    # must see only files supplied by the packages being tested.
    for path in extension_dir.glob("geometry_pyramid*"):
        if path.is_file():
            path.unlink()
    atomic_copy(source_library / f"geometry_pyramid{suffix}", library_dir / f"geometry_pyramid{suffix}")
    for path in sorted(source_extensions.glob("geometry_pyramid*")):
        if path.is_file():
            atomic_copy(path, extension_dir / path.name)
    if not (extension_dir / f"geometry_pyramid--{baseline_version}.sql").is_file():
        raise ValueError(f"The baseline package must contain the genuine {baseline_version} install SQL")


def check_queued_ddl(psql, env):
    """Queue DDL behind the coordinator before workers can read the source."""
    def query(sql):
        return subprocess.check_output([*psql, "-Atq", "-c", sql], env=env, text=True,
                                       timeout=15).strip()

    def wait_lock(app, table, mode, granted):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if query(f"""SELECT EXISTS (SELECT FROM pg_locks l JOIN pg_stat_activity a USING (pid)
                 WHERE a.application_name='{app}' AND l.relation='{table}'::regclass
                   AND l.mode='{mode}' AND l.granted={granted})""") == "t":
                return
            time.sleep(0.02)
        raise RuntimeError(f"{app} did not reach {mode} on {table}, granted={granted}")

    query("""CREATE TABLE lock_points AS SELECT x AS id, ST_Centroid(ST_TileEnvelope(4,x,x)) AS geom
             FROM (VALUES (0),(15)) AS s(x);
             INSERT INTO lock_points VALUES (50, ST_Buffer(ST_Centroid(ST_TileEnvelope(4,0,0)),1000,4096));
             INSERT INTO lock_points SELECT 100+i,ST_Centroid(ST_TileEnvelope(4,i%16,i%16))
               FROM generate_series(1,1000)i""")
    published = """SELECT z,x,y,md5(mvt) FROM _gp_tiles_lock_test ORDER BY z,x,y;
                   SELECT * FROM geometry_pyramid_stats WHERE pyramid_name='lock_test'"""
    for prepared in (True, False):
        config = json.dumps(dict(name="lock_test", sourceSRS=3857, minZoom=4, maxZoom=4,
                                 parallel=4, preparedBuild=prepared))
        build = f"SELECT ST_BuildPyramid('lock_points','geom','id','{config}')"
        query(build)
        before = query(published)
        query("INSERT INTO lock_points VALUES (51,ST_Centroid(ST_TileEnvelope(4,3,4)))")
        bounded = dict(env, PGOPTIONS="-c statement_timeout=15000")
        with subprocess.Popen(psql, env=dict(bounded, PGAPPNAME="gp_gate"), stdin=subprocess.PIPE,
                              text=True) as gate:
            gate.stdin.write("BEGIN; LOCK TABLE geometry_pyramid_stats IN SHARE MODE;\n")
            gate.stdin.flush()
            wait_lock("gp_gate", "geometry_pyramid_stats", "ShareLock", True)
            with subprocess.Popen([*psql, "-c", build], env=dict(bounded, PGAPPNAME="gp_build"),
                                  stderr=subprocess.PIPE, text=True) as builder:
                wait_lock("gp_build", "geometry_pyramid_stats", "RowExclusiveLock", False)
                wait_lock("gp_build", "lock_points", "ShareLock", True)
                with subprocess.Popen([*psql, "-c", "BEGIN; LOCK TABLE lock_points; COMMIT"],
                                      env=dict(bounded, PGAPPNAME="gp_ddl")) as ddl:
                    wait_lock("gp_ddl", "lock_points", "AccessExclusiveLock", False)
                    released = time.monotonic()
                    gate.communicate("COMMIT;\n", timeout=5)
                    _, error = builder.communicate(timeout=10)
                    elapsed = time.monotonic() - released
                    if builder.returncode == 0 or "worker failed:" not in error or "lock_points" not in error:
                        raise RuntimeError(f"Expected a worker lock error, got {error}")
                    if ddl.wait(timeout=5) or gate.returncode:
                        raise RuntimeError("DDL or gate connection failed")
        if not before or query(published) != before:
            raise RuntimeError("Lock conflict changed the published tiles or statistics")
        query(build)
        if query("SELECT to_regclass('_gp_shadow_lock_test') IS NULL AND "
                 "to_regclass('_gp_prep_lock_test') IS NULL AND ST_Tile('lock_test',4,3,4) IS NOT NULL") != "t":
            raise RuntimeError("Retry failed to publish or reclaim scratch tables")
        query("DELETE FROM lock_points WHERE id=51")
        print(f"Queued DDL, rollback and retry, preparedBuild={prepared}, "
              f"lock failure in {elapsed:.3f}s: {error.strip()}", flush=True)
    query("SELECT ST_DropPyramid('lock_test'); DROP TABLE lock_points")


def smoke(args, baseline_staging, baseline_version):
    pg_config = args.pg_config.resolve()
    bindir = Path(pg_value(pg_config, "--bindir"))
    libdir = Path(pg_value(pg_config, "--pkglibdir"))
    extdir = Path(pg_value(pg_config, "--sharedir")) / "extension"
    version = pg_value(pg_config, "--version")
    major_match = re.match(r"PostgreSQL\s+(\d+)", version)
    if not major_match:
        raise ValueError(f"Unrecognized PostgreSQL version: {version}")
    major = int(major_match.group(1))
    if major not in range(15, 19):
        raise ValueError(f"Unsupported PostgreSQL major: {major}; expected 15 through 18")
    windows = os.name == "nt"
    executable_suffix = ".exe" if windows else ""
    executable = lambda name: bindir / (name + executable_suffix)
    suffix = ".dll" if windows else (".dylib" if os.uname().sysname == "Darwin" and major >= 16 else ".so")
    with cluster_directory() as cluster:
        bundle_dir = cluster / "bundle"
        bundle_dir.mkdir()
        bundle = unpack(args.archive.resolve(), bundle_dir)
        manifest = json.loads((bundle / "manifest.json").read_text())
        if manifest["postgresql"]["major"] != major:
            raise ValueError("Bundle and smoke-test PostgreSQL major differ")
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        environment = dict(os.environ)
        environment.update(PGHOST="127.0.0.1" if windows else str(cluster),
                           PGPORT=str(port), PGDATABASE="postgres", PGUSER="gp_package_admin")
        data = cluster / "data"
        log = cluster / "server.log"
        command([executable("initdb"), "-D", data, "--auth=trust", "--no-locale", "-E", "UTF8",
                 "--username=gp_package_admin"], environment)
        options = ["-p", str(port), "-c", "jit=off", "-c", "max_worker_processes=32"]
        if windows:
            options += ["-h", "127.0.0.1"]
            server_options = subprocess.list2cmdline(options)
        else:
            options += ["-k", str(cluster), "-c", "listen_addresses="]
            server_options = shlex.join(options)
        started = False
        try:
            command([executable("pg_ctl"), "-D", data, "-l", log, "-o", server_options, "-w", "start"], environment)
            started = True
            command([executable("createdb"), "gp_upgrade"], environment)
            install_legacy(baseline_staging.resolve(), libdir, extdir, suffix, baseline_version)
            psql = [executable("psql"), "-X", "-v", "ON_ERROR_STOP=1",
                    "-v", f"baseline_version={baseline_version}"]
            command([*psql, "-d", "gp_upgrade", "-v", "seed=true", "-f", TESTS / "package_upgrade.sql"], environment)
            # Every psql process has exited before replacing the native library.
            # Windows additionally locks mapped DLLs until backend exit; stop
            # this private cluster so backend shutdown cannot race the installer.
            if windows:
                command([executable("pg_ctl"), "-D", data, "-m", "fast", "-w", "stop"], environment)
                started = False
                command(["pwsh", "-NoProfile", "-File", bundle / "install.ps1", "-PgConfig", pg_config], environment)
                command([executable("pg_ctl"), "-D", data, "-l", log, "-o", server_options, "-w", "start"], environment)
                started = True
            else:
                command(["bash", bundle / "install.sh", "--pg-config", pg_config], environment)
            command([*psql, "-d", "gp_upgrade", "-v", "seed=false", "-f", TESTS / "package_upgrade.sql"], environment)
            archive = cluster / "upgrade.dump"
            command([executable("pg_dump"), "-Fc", "-f", archive, "gp_upgrade"], environment)
            command([executable("createdb"), "gp_restore"], environment)
            # Deliberately shift OID allocation in the destination.
            command([*psql, "-d", "gp_restore", "-c", "CREATE SCHEMA oid_offset"], environment)
            command([executable("pg_restore"), "--exit-on-error", "-d", "gp_restore", archive], environment)
            command([*psql, "-d", "gp_restore", "-f", TESTS / "package_restore.sql"], environment)
            command([*psql, "-c", "CREATE EXTENSION postgis; CREATE EXTENSION geometry_pyramid;"], environment)
            installed = subprocess.check_output(
                [str(arg) for arg in [*psql, "-At", "-c", "SELECT geometry_pyramid_version()"]],
                env=environment, text=True).strip()
            if installed != manifest["version"]:
                raise ValueError(f"Loaded extension version {installed} differs from bundle {manifest['version']}")
            command([*psql, "-f", TESTS / "session_safety.sql"], environment)
            check_queued_ddl(psql, environment)
        except BaseException:
            if log.exists():
                print(log.read_text(encoding="utf-8", errors="replace")[-16000:])
            raise
        finally:
            if started or (data / "postmaster.pid").exists():
                command([executable("pg_ctl"), "-D", data, "-m", "fast", "-w", "stop"], environment)
    print(f"Packaged installation and v{baseline_version} upgrade passed: {args.archive.name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--legacy-staging", type=Path, required=True)
    parser.add_argument("--previous-staging", type=Path)
    parser.add_argument("--v013-staging", type=Path)
    parser.add_argument("--pg-config", type=Path, required=True)
    args = parser.parse_args()
    smoke(args, args.legacy_staging, "0.1.0")
    if args.previous_staging:
        smoke(args, args.previous_staging, "0.1.2")
    if args.v013_staging:
        smoke(args, args.v013_staging, "0.1.3")


if __name__ == "__main__":
    main()
