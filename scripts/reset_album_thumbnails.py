#!/usr/bin/env python3
"""Reset generated thumbnail state for one LAP album.

Run this only while LAP is fully stopped. The script deletes rows from
``athumbs`` for the selected album and removes that album's thumbnail cache
directory. Album, folder, file, scan, and embedding data are left untouched.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import sqlite3
import sys


APP_IDENTIFIER = "com.julyx10.lap"


def default_app_dir() -> Path | None:
    local_app_data = os.environ.get("LOCALAPPDATA")
    if not local_app_data:
        return None
    return Path(local_app_data) / f"{APP_IDENTIFIER}.debug"


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Remove generated thumbnails for one album without removing its "
            "scan/index data. With no --album-id, lists the albums."
        )
    )
    parser.add_argument(
        "--app-dir",
        type=Path,
        default=default_app_dir(),
        help=(
            "LAP app-data/cache directory. Defaults to the Windows debug app "
            "directory under LOCALAPPDATA."
        ),
    )
    parser.add_argument(
        "--library-id",
        help="Library ID. Defaults to current_library_id in app-config.json.",
    )
    parser.add_argument(
        "--db",
        type=Path,
        help="Library database path; useful with custom database storage.",
    )
    parser.add_argument(
        "--cache-root",
        type=Path,
        help="Cache directory containing the per-library folder; defaults to --app-dir.",
    )
    parser.add_argument("--album-id", type=int, help="Album to reset.")
    parser.add_argument(
        "--execute",
        action="store_true",
        help="Perform the reset. Without this flag, only show what would change.",
    )
    return parser.parse_args()


def load_config(app_dir: Path) -> dict:
    config_path = app_dir / "app-config.json"
    try:
        return json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise RuntimeError(f"Cannot read {config_path}: {error}") from error


def database_path(args: argparse.Namespace, config: dict, library_id: str) -> Path:
    if args.db:
        return args.db

    custom_dir = config.get("db_storage_dir")
    if custom_dir:
        path = Path(custom_dir)
        if not path.is_absolute():
            raise RuntimeError(
                "The configured database directory is not usable in this shell; "
                "pass --db explicitly."
            )
        return path / f"{library_id}.db"

    return args.app_dir / "libraries" / f"{library_id}.db"


def album_rows(connection: sqlite3.Connection) -> list[tuple]:
    return connection.execute(
        """
        SELECT a.id,
               COUNT(DISTINCT f.id) AS file_count,
               COUNT(DISTINCT t.file_id) AS thumb_count,
               a.name,
               a.path
        FROM albums a
        LEFT JOIN afolders d ON d.album_id = a.id
        LEFT JOIN afiles f ON f.folder_id = d.id
        LEFT JOIN athumbs t ON t.file_id = f.id
        GROUP BY a.id
        ORDER BY a.id
        """
    ).fetchall()


def print_albums(connection: sqlite3.Connection) -> None:
    print("ID\tFILES\tTHUMBS\tNAME\tPATH")
    for row in album_rows(connection):
        print(*row, sep="\t")


def cache_stats(path: Path) -> tuple[int, int]:
    if not path.exists():
        return 0, 0
    file_count = 0
    byte_count = 0
    for entry in path.rglob("*"):
        if entry.is_file():
            file_count += 1
            try:
                byte_count += entry.stat().st_size
            except OSError:
                pass
    return file_count, byte_count


def validate_cache_target(cache_root: Path, library_id: str, album_id: int) -> Path:
    library_root = (cache_root / library_id).resolve()
    target = (library_root / str(album_id)).resolve()
    if target.parent != library_root or target == cache_root.resolve():
        raise RuntimeError(f"Refusing unsafe cache target: {target}")
    return target


def main() -> int:
    args = parse_args()
    if args.app_dir is None:
        print("error: --app-dir is required outside Windows", file=sys.stderr)
        return 2

    args.app_dir = args.app_dir.expanduser().resolve()
    config = load_config(args.app_dir)
    library_id = args.library_id or config.get("current_library_id")
    if not library_id or Path(library_id).name != library_id:
        raise RuntimeError(f"Invalid library ID: {library_id!r}")

    db_path = database_path(args, config, library_id).expanduser().resolve()
    if not db_path.is_file():
        raise RuntimeError(f"Library database not found: {db_path}")

    uri = f"file:{db_path.as_posix()}?mode={'rw' if args.execute else 'ro'}"
    connection = sqlite3.connect(uri, uri=True, timeout=1.0)
    try:
        if args.album_id is None:
            print(f"Library: {library_id} ({db_path})")
            print_albums(connection)
            return 0
        if args.album_id <= 0:
            raise RuntimeError("Album ID must be positive")

        album = connection.execute(
            "SELECT name, path FROM albums WHERE id = ?", (args.album_id,)
        ).fetchone()
        if album is None:
            raise RuntimeError(f"Album {args.album_id} does not exist in {db_path}")

        thumb_count = connection.execute(
            """
            SELECT COUNT(*)
            FROM athumbs t
            JOIN afiles f ON f.id = t.file_id
            JOIN afolders d ON d.id = f.folder_id
            WHERE d.album_id = ?
            """,
            (args.album_id,),
        ).fetchone()[0]

        cache_root = (args.cache_root or args.app_dir).expanduser().resolve()
        cache_dir = validate_cache_target(cache_root, library_id, args.album_id)
        cache_files, cache_bytes = cache_stats(cache_dir)

        print(f"Library:    {library_id}")
        print(f"Database:   {db_path}")
        print(f"Album:      {args.album_id} ({album[0]})")
        print(f"Album path: {album[1]}")
        print(f"DB rows:    {thumb_count}")
        print(f"Cache:      {cache_dir}")
        print(f"Cache files:{cache_files:>9} ({cache_bytes / (1024 * 1024):.1f} MiB)")

        if not args.execute:
            print("Dry run only. Quit LAP, then add --execute to reset this album.")
            return 0

        print("Resetting thumbnails; LAP must remain stopped...")
        connection.execute("PRAGMA busy_timeout = 1000")
        connection.execute("BEGIN IMMEDIATE")
        cursor = connection.execute(
            """
            DELETE FROM athumbs
            WHERE file_id IN (
                SELECT f.id
                FROM afiles f
                JOIN afolders d ON d.id = f.folder_id
                WHERE d.album_id = ?
            )
            """,
            (args.album_id,),
        )
        connection.commit()

        if cache_dir.exists():
            shutil.rmtree(cache_dir)

        print(f"Done: removed {cursor.rowcount} DB rows and {cache_files} cache files.")
        print("Album scan/file records were not changed.")
        return 0
    finally:
        connection.close()


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (RuntimeError, OSError, sqlite3.Error) as error:
        print(f"error: {error}", file=sys.stderr)
        raise SystemExit(1)
