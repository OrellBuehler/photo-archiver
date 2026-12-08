#!/usr/bin/env python3
"""Builds gazetteer.z, the offline list of towns behind the place suggestions.

The data is GeoNames (https://www.geonames.org), licensed CC BY 4.0. Download these
files into one folder (they are not kept in the repository):

    https://download.geonames.org/export/dump/cities500.zip   (unzip it)
    https://download.geonames.org/export/dump/countryInfo.txt
    https://download.geonames.org/export/dump/admin1CodesASCII.txt
    https://download.geonames.org/export/dump/alternateNamesV2.zip   (leave it zipped)

and run, from this folder:

    python3 -I build-gazetteer.py <folder with the downloads> gazetteer.z

What it keeps: every place of cities500.txt (towns of 500 people and up) with its name,
its region and country, its position to three decimals (about 100 m) and its population,
which only orders the suggestions. For matching, a town also keeps the names other
languages call it by (German, French, Italian, English, Spanish, Dutch and Portuguese,
so `München` finds `Munich`), as long as they are written in Latin letters and not
historic, and are not just another way of typing a name that has umlauts.

The file is zlib-compressed text, one line each: `#PA-GAZETTEER 1`, then `#C` lines
(country code, name), `#R` lines (`CC.region` code, region name) and one town per line:

    CC <TAB> region code <TAB> name <TAB> other names joined by | <TAB> lat <TAB> lon <TAB> population

Towns are sorted by country and region, which is what makes it compress well.
"""

import re
import sys
import unicodedata
import zipfile
import zlib
from pathlib import Path

LANGUAGES = {"de", "fr", "it", "en", "es", "nl", "pt"}
MAX_OTHER_NAMES = 10
LATIN = re.compile(r"^[A-Za-zÀ-ɏḀ-ỿ][A-Za-zÀ-ɏḀ-ỿ '.\-]*$")


def fold(text):
    text = text.lower().replace("ß", "ss")
    text = unicodedata.normalize("NFD", text)
    return "".join(c for c in text if unicodedata.category(c) != "Mn")


def fold_german(text):
    for plain, spelled in (("ä", "ae"), ("ö", "oe"), ("ü", "ue")):
        text = text.lower().replace(plain, spelled)
    return fold(text)


def clean(text):
    return text.replace("\t", " ").replace("|", " ").strip()


def main(folder, out):
    folder = Path(folder)

    countries = {}
    for line in (folder / "countryInfo.txt").read_text(encoding="utf-8").splitlines():
        if not line.startswith("#") and line.strip():
            fields = line.split("\t")
            countries[fields[0]] = fields[4]

    regions = {}
    for line in (folder / "admin1CodesASCII.txt").read_text(encoding="utf-8").splitlines():
        code, name = line.split("\t")[:2]
        regions[code] = name

    towns = []
    for line in (folder / "cities500.txt").read_text(encoding="utf-8").splitlines():
        f = line.split("\t")
        towns.append(
            {
                "id": int(f[0]),
                "name": clean(f[1]),
                "ascii": clean(f[2]),
                "lat": float(f[4]),
                "lon": float(f[5]),
                "cc": f[8],
                "admin": f[10],
                "pop": int(f[14] or 0),
                "other": [],
            }
        )
    by_id = {t["id"]: t for t in towns}

    with zipfile.ZipFile(folder / "alternateNamesV2.zip") as z:
        with z.open("alternateNamesV2.txt") as names:
            for raw in names:
                f = raw.decode("utf-8").rstrip("\n").split("\t")
                town = by_id.get(int(f[1]))
                # f[2] language, f[3] the name, f[7] is-historic.
                if town is not None and f[2] in LANGUAGES and not (len(f) > 7 and f[7] == "1"):
                    town["other"].append(clean(f[3]))

    rows = []
    for t in towns:
        seen = {fold(t["name"])}
        other = []
        for name in [t["ascii"]] + t["other"]:
            key = fold(name)
            if len(name) >= 3 and LATIN.match(name) and key not in seen:
                seen.add(key)
                other.append(name)
        # `Muenchen` is only how `München` is typed without umlauts, which the
        # program matches by itself.
        spelled = {fold_german(n) for n in [t["name"]] + other if fold_german(n) != fold(n)}
        other = [n for n in other if fold(n) not in spelled]
        number = lambda x: f"{x:.3f}".rstrip("0").rstrip(".")
        rows.append(
            (
                t["cc"],
                t["admin"],
                t["name"],
                "|".join(sorted(other)[:MAX_OTHER_NAMES]),
                number(t["lat"]),
                number(t["lon"]),
                str(t["pop"]),
            )
        )
    rows.sort(key=lambda r: (r[0], r[1], r[2]))

    used = {r[0] for r in rows}
    lines = ["#PA-GAZETTEER 1"]
    lines += [f"#C\t{cc}\t{countries[cc]}" for cc in sorted(used)]
    lines += [
        f"#R\t{cc}.{admin}\t{regions[f'{cc}.{admin}']}"
        for cc, admin in sorted({(r[0], r[1]) for r in rows})
        if f"{cc}.{admin}" in regions
    ]
    lines += ["\t".join(r) for r in rows]
    text = "\n".join(lines).encode("utf-8")
    Path(out).write_bytes(zlib.compress(text, 9))
    print(f"{len(rows)} towns, {len(text)} bytes of text, {Path(out).stat().st_size} compressed")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
