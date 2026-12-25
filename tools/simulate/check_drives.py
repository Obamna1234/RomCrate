"""Import & sort onto and off a USB-style or network drive, with the real CLI.

Usage: python check_drives.py <romstacker-cli> <work dir on this PC> <folder on the drive> <label> [--fat32]

The drive is made by the workflow (a real FAT32 / exFAT drive image, or a
network share). Made-up test files only, no real games. Checks:

1. PC -> drive, copy: every game arrives intact, names that differ only in
   upper/lower case both survive (FAT and exFAT ignore case), a second run
   copies nothing, undo leaves the drive without games and the PC untouched
2. drive -> PC, move (a different drive, so copy + delete): nothing lost, and
   undo puts every file back on the drive exactly
3. a move within the drive (rename): undo puts it back
4. a copy onto the drive killed halfway: import-recover leaves no half-written
   file and the original whole
5. --fat32 only: a game over 4 GB is flagged in the preview as too big for the
   drive and is never copied, while the other games are

Exits 1 if any check fails.
"""

import hashlib
import os
import shutil
import subprocess
import sys
import time

cli, work, drive = (os.path.abspath(a) for a in sys.argv[1:4])
label = sys.argv[4]
FAT32 = "--fat32" in sys.argv
WIN = os.name == "nt"
fails = []


def ok(cond, msg):
    print(("PASS  " if cond else "FAIL  ") + f"[{label}] " + msg, flush=True)
    if not cond:
        fails.append(msg)


def put(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)
    return path


def nes(tag):
    return b"NES\x1a" + bytes([1, 1, 0, 0]) + bytes(8) + tag.encode().ljust(16384, b"\0")


def gba(tag):
    r = bytearray(0x200)
    r[0xA0:0xAC] = tag.encode()[:12].ljust(12, b"\0")
    r[0xAC:0xB0] = b"ATST"
    r[0xB0:0xB2] = b"01"
    r[0xB2] = 0x96
    c = 0
    for b in r[0xA0:0xBD]:
        c = (c - b) & 0xFF
    r[0xBD] = (c - 0x19) & 0xFF
    return bytes(r)


def md5(p):
    h = hashlib.md5()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def snapshot(root):
    out = {}
    if not os.path.exists(root):
        return out
    for top, _, files in os.walk(root):
        for f in files:
            if f.startswith("."):
                continue  # drive housekeeping (e.g. macOS ._ files)
            p = os.path.join(top, f)
            out[os.path.relpath(p, root)] = md5(p)
    return out


def games(root):
    return {k: v for k, v in snapshot(root).items() if not k.split(os.sep)[0].startswith("_")}


def run(*args):
    r = subprocess.run([cli, *args], capture_output=True, text=True, encoding="utf-8", errors="replace")
    return r.returncode, r.stdout + r.stderr


def fresh(p):
    shutil.rmtree(p, ignore_errors=True)
    os.makedirs(p, exist_ok=True)
    return p


pc_src, pc_roms = fresh(os.path.join(work, "pc-games")), fresh(os.path.join(work, "pc-ROMs"))
d_roms, d_in = os.path.join(drive, "ROMs"), os.path.join(drive, "incoming")
shutil.rmtree(d_roms, ignore_errors=True)
shutil.rmtree(d_in, ignore_errors=True)

# ---- 1. PC -> drive, copy
put(os.path.join(pc_src, "Plain Game.nes"), nes("plain"))
put(os.path.join(pc_src, "Ünïcødé Spïel.gba"), gba("UNICODE"))
put(os.path.join(pc_src, "one", "Case Game.nes"), nes("upper"))
put(os.path.join(pc_src, "two", "CASE GAME.nes"), nes("lower, different"))
before = snapshot(pc_src)
code, out = run("import", "--from", pc_src, "--to", d_roms, "--yes")
print(out[-900:])
ok(code == 0 and "0 failed" in out, "copy onto the drive ran with nothing failed")
got = set(games(d_roms).values())
ok(set(before.values()) <= got, "every game arrived on the drive intact")
ok(sum(1 for k in games(d_roms) if "case game" in k.lower()) == 2, "'Case Game' and 'CASE GAME' both survive")
ok(not any(k.endswith(".part") for k in snapshot(d_roms)), "no half-written files")
code, out = run("import", "--from", pc_src, "--to", d_roms, "--yes")
ok(code == 0 and "Done: 0 imported" in out, "a second run copies nothing")
code, out = run("import-undo", "--last")
print(out[-400:])
ok(code == 0 and not games(d_roms), "undo leaves the drive without games")
ok(snapshot(pc_src) == before, "the PC folder is untouched")

# ---- 2. drive -> PC, move (different drives)
put(os.path.join(d_in, "Drive Game.nes"), nes("on the drive"))
put(os.path.join(d_in, "sub", "Drive Game 2.gba"), gba("DRIVEGAME2"))
d_before = snapshot(d_in)
code, out = run("import", "--from", d_in, "--to", pc_roms, "--move", "--yes")
print(out[-600:])
ok(code == 0 and "0 failed" in out, "move from the drive ran with nothing failed")
have = set(snapshot(d_in).values()) | set(games(pc_roms).values())
ok(set(d_before.values()) <= have, "nothing lost moving off the drive")
ok(set(d_before.values()) <= set(games(pc_roms).values()), "the games are on the PC")
code, out = run("import-undo", "--last")
print(out[-400:])
ok(code == 0 and snapshot(d_in) == d_before, "undo puts every file back on the drive exactly")
ok(not games(pc_roms), "and the PC's ROMs folder is empty again")

# ---- 3. a move within the drive
code, out = run("import", "--from", d_in, "--to", d_roms, "--move", "--yes")
ok(code == 0 and "0 failed" in out and set(d_before.values()) <= set(games(d_roms).values()), "a move within the drive works")
code, out = run("import-undo", "--last")
ok(code == 0 and snapshot(d_in) == d_before and not games(d_roms), "undo puts it back")

# ---- 4. a copy onto the drive killed halfway
big_src = fresh(os.path.join(work, "big"))
big = put(os.path.join(big_src, "Huge Game.gba"), gba("HUGEGAME"))
with open(big, "ab") as f:
    block = os.urandom(1 << 20)
    for _ in range(400):
        f.write(block)
big_before = snapshot(big_src)
d_roms2 = os.path.join(drive, "ROMs2")
shutil.rmtree(d_roms2, ignore_errors=True)
p = subprocess.Popen([cli, "import", "--from", big_src, "--to", d_roms2, "--yes"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
cut, t0 = False, time.time()
while time.time() - t0 < 300 and p.poll() is None:
    if any(f.endswith(".part") for _, _, fs in os.walk(d_roms2) for f in fs):
        time.sleep(0.2)
        p.kill()
        cut = True
        break
    time.sleep(0.02)
p.wait()
if not cut:
    print("NOTE  the copy finished before it could be cut off; the crash part didn't run")
else:
    code, out = run("import-recover")
    print(out[-400:])
    ok(code == 0 and "put back as it was" in out, "import-recover rolls back the cut-off game")
    left = snapshot(d_roms2)
    ok(not any(k.endswith(".part") or k.endswith("Huge Game.gba") for k in left), f"no half-written file left on the drive {list(left)}")
    ok(snapshot(big_src) == big_before, "the original is whole")

# ---- 5. FAT32's 4 GB limit
if FAT32:
    huge_src = fresh(os.path.join(work, "huge"))
    put(os.path.join(huge_src, "Small.nes"), nes("small"))
    h = put(os.path.join(huge_src, "Over Four GB.gba"), gba("OVER4GB"))
    with open(h, "r+b") as f:
        f.truncate((1 << 32) + 4096)  # sparse: nothing written
    code, out = run("import", "--from", huge_src, "--to", d_roms)
    print(out[-900:])
    ok("Too big for this drive" in out, "the preview flags the game over 4 GB")
    t0 = time.time()
    code, out = run("import", "--from", huge_src, "--to", d_roms, "--yes")
    ok(code == 0 and "1 imported" in out and "0 failed" in out, "the other game is still imported")
    ok(time.time() - t0 < 60, f"and nothing tried to copy 4 GB first ({time.time() - t0:.0f} s)")
    ok(not any("Over Four GB" in k for k in snapshot(d_roms)), "nothing of the big game is on the drive")

print(f"\n[{label}] {len(fails)} failed" if fails else f"\n[{label}] all passed")
sys.exit(1 if fails else 0)
