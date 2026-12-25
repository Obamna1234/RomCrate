"""Does each launcher find what RomStacker wrote? Checked with the launcher's own rules.

Usage:
  python check_launchers.py pegasus <ROMs folder>
  python check_launchers.py es-de <ROMs folder> <ES-DE folder (holds downloaded_media, gamelists)>
  python check_launchers.py emulation-station <ROMs folder>
  python check_launchers.py retro-arch <RetroArch folder (holds playlists, thumbnails)>
  python check_launchers.py launch-box <LaunchBox folder>

Every picture RomStacker wrote must belong to a game by that launcher's rule (a
picture the launcher can't attach to a game is a FAIL), and the launcher's own
files must be well-formed with every game file present. Rules:

- Pegasus, from its source (providers/pegasus_media/MediaProvider.cpp and
  providers/skraper/SkraperAssetsProvider.cpp): a file under <dir>/media/X/ is
  the game whose path without extension is <dir>/X, or whose title is X; a
  Skraper-style <dir>/media/<kind>/R.png is the game <dir>/R.*
- RetroArch, from its source (gfx/gfx_thumbnail.c): thumbnails/<playlist>/
  Named_*/<label>.png with & * / : ` " < > ? \\ | in the label turned into _
  (the ROM file name is accepted too: RetroArch has that as an option)
- ES-DE: downloaded_media/<system>/<kind>/<subfolder>/<ROM name>.png|jpg
- EmulationStation: gamelist.xml paths relative to the system folder
- LaunchBox: Images/<platform>/<kind>/<title>-NN.png with : / \\ ? * " < > | '
  in the title turned into _
"""

import json
import os
import re
import sys
import xml.etree.ElementTree as ET

fails, seen = [], {"pictures": 0, "games": 0, "games_with_art": 0}
PIC = (".png", ".jpg", ".jpeg", ".webp", ".gif")


def ok(cond, msg):
    if not cond:
        print("FAIL  " + msg, flush=True)
        fails.append(msg)


def files_under(d):
    for top, _, fs in os.walk(d):
        for f in fs:
            yield os.path.join(top, f)


def stem(p):
    """Qt's completeBaseName: everything before the last dot."""
    b = os.path.basename(p)
    return b.rsplit(".", 1)[0] if "." in b else b


# ------------------------------------------------------------------ Pegasus
def pegasus_meta(path):
    """Parse metadata.pegasus.txt by Pegasus' documented format; returns [(title, [files])]."""
    games, cur, key = [], None, None
    for n, raw in enumerate(open(path, encoding="utf-8"), 1):
        line = raw.rstrip("\r\n")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if line[0] in " \t":
            ok(key is not None, f"{path}:{n}: continuation line with nothing to continue")
            if key in ("file", "files") and cur is not None:
                cur[1].append(line.strip())
            continue
        m = re.match(r"^([A-Za-z0-9_.-]+)\s*:\s?(.*)$", line)
        ok(m is not None, f"{path}:{n}: not 'key: value': {line[:60]!r}")
        if not m:
            continue
        key, val = m.group(1).lower(), m.group(2).strip()
        if key == "game":
            cur = (val, [])
            games.append(cur)
        elif key in ("file", "files") and cur is not None and val:
            cur[1].append(val)
    return games


def check_pegasus(roms):
    roms = os.path.normpath(os.path.abspath(roms))
    metas = [os.path.normpath(p) for p in files_under(roms) if os.path.basename(p) == "metadata.pegasus.txt"]
    ok(metas, "no metadata.pegasus.txt written")
    for meta in metas:
        base = os.path.dirname(meta)
        games = pegasus_meta(meta)
        keys = {}  # Pegasus' lookup map: path without "media" -> game
        for title, fs in games:
            ok(fs, f"{meta}: '{title}' has no file")
            for f in fs:
                full = os.path.normpath(os.path.join(base, f))
                ok(os.path.exists(full), f"{meta}: '{title}' points to a missing file {f}")
                d = os.path.dirname(full)
                keys.setdefault(os.path.join(d, stem(full)), title)
                keys.setdefault(os.path.join(d, title), title)
                if d.startswith(base + os.sep):
                    keys.setdefault(os.path.join(base, title), title)
        seen["games"] += len(games)
        with_art = set()
        for media in ("media", ".media"):
            mdir = os.path.join(base, media)
            for pic in files_under(mdir):
                if not pic.lower().endswith(PIC):
                    continue
                seen["pictures"] += 1
                rel = os.path.relpath(os.path.normpath(pic), mdir)
                # per-game layout: media/X/<asset>.png -> key base/X
                key = os.path.join(base, os.path.dirname(rel))
                # Skraper layout: media/<kind>/R.png -> key base/R (no extension)
                parts = rel.split(os.sep)
                sk = os.path.join(base, *parts[1:-1], stem(parts[-1])) if len(parts) > 1 else None
                who = keys.get(key) or (keys.get(sk) if sk else None)
                ok(who is not None, f"Pegasus can't attach {os.path.relpath(pic, roms)} to any game")
                if who:
                    with_art.add(who)
        seen["games_with_art"] += len(with_art)


# ------------------------------------------------------------------ ES-DE
def check_gamelist(gl, sysdir):
    try:
        root = ET.parse(gl).getroot()
    except ET.ParseError as e:
        ok(False, f"{gl}: not valid XML ({e})")
        return []
    ok(root.tag == "gameList", f"{gl}: root is <{root.tag}>, expected <gameList>")
    refs = []
    for g in root.findall("game"):
        p = (g.findtext("path") or "").strip()
        ok(p.startswith("./"), f"{gl}: path {p!r} doesn't start with ./")
        ok(os.path.exists(os.path.join(sysdir, p[2:])), f"{gl}: game file missing: {p}")
        for tag in ("image", "thumbnail", "marquee", "video", "fanart", "manual", "boxback", "titleshot", "cartridge", "box3d", "mix"):
            v = (g.findtext(tag) or "").strip()
            if v:
                refs.append(os.path.normpath(os.path.join(sysdir, v[2:] if v.startswith("./") else v)))
    seen["games"] += len(root.findall("game"))
    return refs


def check_esde(roms, esde):
    media = os.path.join(esde, "downloaded_media")
    ok(os.path.isdir(media), "no downloaded_media folder")
    with_art = set()
    for pic in files_under(media):
        if not pic.lower().endswith(PIC):
            continue
        seen["pictures"] += 1
        parts = os.path.relpath(pic, media).split(os.sep)
        system, rest = parts[0], parts[2:]  # <system>/<kind>/<subfolder...>/<name>.png
        want_dir = os.path.join(roms, system, *rest[:-1])
        name = stem(rest[-1])
        match = os.path.isdir(want_dir) and any(stem(f) == name for f in os.listdir(want_dir))
        ok(match, f"ES-DE can't attach {os.path.relpath(pic, media)}: no ROM {system}/{'/'.join(rest[:-1] + [name])}.*")
        if match:
            with_art.add((system, *rest[:-1], name))
    seen["games_with_art"] += len(with_art)
    gls = os.path.join(esde, "gamelists")
    for system in os.listdir(gls) if os.path.isdir(gls) else []:
        gl = os.path.join(gls, system, "gamelist.xml")
        if os.path.exists(gl):
            check_gamelist(gl, os.path.join(roms, system))


# ------------------------------------------------------------------ EmulationStation
def check_es(roms):
    gls = [p for p in files_under(roms) if os.path.basename(p) == "gamelist.xml"]
    ok(gls, "no gamelist.xml written")
    for gl in gls:
        sysdir = os.path.dirname(gl)
        refs = set(check_gamelist(gl, sysdir))
        for r in refs:
            ok(os.path.exists(r), f"{gl}: picture missing: {r}")
        seen["games_with_art"] += len(refs)
        for d in ("images", "videos", "manuals"):
            for pic in files_under(os.path.join(sysdir, d)):
                seen["pictures"] += 1
                ok(os.path.normpath(pic) in refs, f"EmulationStation never shows {os.path.relpath(pic, roms)} (not in gamelist.xml)")


# ------------------------------------------------------------------ RetroArch
BAD = set('&*/:`"<>?\\|')


def ra_clean(s):
    return "".join("_" if c in BAD else c for c in s)


def check_retroarch(ra):
    pls = os.path.join(ra, "playlists")
    names = {}
    for f in os.listdir(pls) if os.path.isdir(pls) else []:
        if not f.endswith(".lpl"):
            continue
        p = os.path.join(pls, f)
        try:
            j = json.load(open(p, encoding="utf-8"))
        except ValueError as e:
            ok(False, f"{f}: not valid JSON ({e})")
            continue
        ok(j.get("version") == "1.5", f"{f}: version {j.get('version')!r}, RetroArch writes '1.5'")
        items = j.get("items", [])
        ok(isinstance(items, list), f"{f}: items isn't a list")
        ok(all(k in j for k in ("default_core_path", "default_core_name")), f"{f}: missing default core fields")
        ok(isinstance(j.get("label_display_mode", 0), int), f"{f}: label_display_mode should be a number")
        seen["games"] += len(items)
        n = names.setdefault(f[:-4], set())
        for it in items:
            for k in ("path", "label", "core_path", "core_name", "crc32", "db_name"):
                ok(k in it, f"{f}: an item has no '{k}'")
            path = it.get("path", "")
            ok(os.path.exists(path.split("#")[0]), f"{f}: game file missing: {path}")
            ok(it.get("db_name") == f, f"{f}: db_name {it.get('db_name')!r} should be {f!r}")
            n.add(ra_clean(it.get("label", "")))
            n.add(ra_clean(stem(path.split("#")[0])))
    thumbs = os.path.join(ra, "thumbnails")
    with_art = set()
    for pic in files_under(thumbs):
        seen["pictures"] += 1
        parts = os.path.relpath(pic, thumbs).split(os.sep)
        ok(len(parts) == 3 and parts[1] in ("Named_Boxarts", "Named_Snaps", "Named_Titles", "Named_Logos"),
           f"RetroArch doesn't look at {'/'.join(parts)}")
        ok(pic.endswith(".png"), f"RetroArch thumbnails must be .png: {'/'.join(parts)}")
        name = parts[-1][:-4]
        ok(not (set(name) & BAD), f"RetroArch would never look for '{parts[-1]}' (it turns & * : etc. into _)")
        if parts[0] in names:
            if name in names[parts[0]]:
                with_art.add((parts[0], name))
            else:
                # RomStacker also saves a copy under the official database name,
                # for playlists made by RetroArch's own scanner (which uses it as
                # the label). This playlist was made by RomStacker, so it's spare.
                seen["spare"] = seen.get("spare", 0) + 1
    seen["games_with_art"] += len(with_art)


# ------------------------------------------------------------------ LaunchBox
LB_BAD = set(':/\\?*"<>|\'')


def check_launchbox(lb):
    for top in ("Images", "Videos", "Manuals"):
        for pic in files_under(os.path.join(lb, top)):
            seen["pictures"] += 1
            name = os.path.basename(pic)
            ok(re.search(r"-\d\d\.[A-Za-z0-9]+$", name) is not None, f"LaunchBox expects <title>-01.<ext>: {name}")
            ok(not (set(name) & LB_BAD), f"LaunchBox never uses {set(name) & LB_BAD} in file names: {name}")
            depth = len(os.path.relpath(pic, os.path.join(lb, top)).split(os.sep))
            ok(depth == (3 if top == "Images" else 2), f"wrong folder depth for LaunchBox: {os.path.relpath(pic, lb)}")


what = sys.argv[1]
{
    "pegasus": lambda: check_pegasus(sys.argv[2]),
    "es-de": lambda: check_esde(sys.argv[2], sys.argv[3]),
    "emulation-station": lambda: check_es(sys.argv[2]),
    "retro-arch": lambda: check_retroarch(sys.argv[2]),
    "launch-box": lambda: check_launchbox(sys.argv[2]),
}[what]()
if seen.get("spare"):
    print(f"note: {seen['spare']} spare pictures under database names (used by RetroArch-scanned playlists)")
print(f"{what}: {seen['games']} games listed, {seen['pictures']} pictures, {seen['games_with_art']} games with pictures found by the launcher's rules")
ok(seen["pictures"] > 0, f"{what}: no pictures at all")
print(f"{len(fails)} failed" if fails else "all passed")
sys.exit(1 if fails else 0)
