#!/usr/bin/env python3
"""Compare tagging prompts and image sizes on a sample of your own photos.

  compare.py sample <library-root> <sample.json> [--n 50] [--seed 1]
  compare.py run    <sample.json> <results.jsonl> [--url http://localhost:11434/v1] [--model qwen3-vl:32b-instruct]
                    [--only VARIANT,...]
  compare.py page   <sample.json> <results.jsonl> <out.html> [--variants V1,V2,...]
  compare.py stats  <results.jsonl>
  compare.py reparse <results.jsonl>     (re-derive keywords after changing the clean-up; no model calls)

`sample` picks a plain random sample of the library, so it resembles the bulk run.
`run` sends every photo through every variant (see VARIANTS) to an OpenAI-compatible
endpoint and appends one JSON line per result; it skips results already in the file, so it
can be stopped and restarted. `page` writes a single self-contained HTML file: for each photo,
the variants side by side in a random order with their names hidden, so you can pick the
best one blind; your picks are kept in the browser and can be exported as JSON. `stats` prints
per-variant timing and vocabulary numbers.

Needs Pillow. Nothing is written to the photos.
"""

import argparse
import base64
import html
import io
import json
import os
import random
import re
import sys
import time
import urllib.request
from collections import Counter, defaultdict

from PIL import Image, ImageOps

EXTENSIONS = {".jpg", ".jpeg", ".png"}
IGNORE_DIRS = {"@eaDir", "#recycle", "#snapshot", ".SynologyWorkingDirectory", "@tmp", ".@__thumb", "@Recycle"}

# ---------------------------------------------------------------- prompts

CURRENT = (
    "List 3 to 8 concise keywords for this photo. Start with the setting or location (for example: "
    "beach, kitchen, forest, concert, city street), then the main subjects and what they are doing. "
    "Prefer words a person would search for over textures, colours or minor details. Respond with ONLY "
    "a comma-separated list of lowercase keywords and nothing else — no numbering, no sentences, no explanation."
)

PROMPT_A = """You are tagging a personal photo library so people can find photos by searching.

Output 3 to 8 keywords as one comma-separated line, lowercase, nothing else.

Rules:
- First keyword: the setting (where the photo was taken).
- Then: the event or occasion if there is one, then the main subjects, then at most two activities.
- Each keyword is a plain noun or noun phrase of one or two words, singular ("dog", not "dogs"; "birthday cake", not "cake on table").
- Activities are single -ing words ("swimming", "dancing", "singing").
- Use the most common everyday word, and use only one word per concept: if "concert" applies, do not also add "live music", "performance" or "show".
- When a term from this list fits, use it exactly as written:
  beach, lake, river, mountain, forest, park, garden, backyard, home, kitchen, living room, bedroom, restaurant, bar, city, street, stadium, concert venue, theater, museum, church, school, airport, car, boat, hotel, pool, snow, campsite, zoo, farm, store, office,
  concert, festival, wedding, birthday, christmas, halloween, thanksgiving, graduation, party, holiday dinner, parade, sports game, hike, camping, road trip,
  baby, child, family, couple, group, crowd, selfie, portrait, dog, cat, horse, bird, musician, band, stage, guitar, drum, microphone, food, cake, christmas tree, gift, beach ball, fireworks, sunset
- Do NOT include: colours, clothing, lighting, mood or emotions, weather unless it is the subject (snow, rain), "indoor", "outdoor", "daytime", "nighttime", "people", number words, camera or photo terms.

Examples of the format:
beach, family, child, sand castle, swimming
concert venue, concert, band, guitar, crowd
home, birthday, child, cake, candle"""

SETTINGS = ["home", "kitchen", "living room", "bedroom", "backyard", "garden", "park", "beach", "lake", "river",
            "mountain", "forest", "desert", "snow", "city", "street", "restaurant", "bar", "stadium", "concert venue",
            "theater", "museum", "church", "school", "office", "store", "airport", "car", "boat", "hotel", "pool",
            "campsite", "farm", "zoo", "amusement park", "other indoor", "other outdoor"]
EVENTS = ["none", "concert", "festival", "wedding", "birthday", "christmas", "halloween", "thanksgiving", "easter",
          "new year", "graduation", "party", "holiday meal", "sports game", "parade", "vacation", "hike", "camping",
          "road trip", "school event", "funeral", "baby shower"]

SCHEMA_B = {
    "type": "object",
    "required": ["setting", "event", "people", "subjects", "activities", "caption"],
    "properties": {
        "setting": {"type": "string", "enum": SETTINGS},
        "event": {"type": "string", "enum": EVENTS},
        "people": {"type": "integer", "minimum": 0},
        "subjects": {"type": "array", "items": {"type": "string"}, "maxItems": 4},
        "activities": {"type": "array", "items": {"type": "string"}, "maxItems": 2},
        "caption": {"type": "string"},
    },
}

PROMPT_B = """Describe this personal photo for a searchable photo library. Return only JSON matching this schema:
{schema}

Field rules:
- setting: where the photo was taken; pick the closest value from the list.
- event: the occasion, or "none" if it is an everyday photo.
- people: how many people are clearly visible (0 if none).
- subjects: up to 4 main things in the photo as singular everyday nouns of one or two words (e.g. "dog", "birthday cake", "guitar", "sand castle"). No colours, clothing, or adjectives. Do not repeat the setting or event.
- activities: up to 2 single -ing verbs for what the subjects are doing (e.g. "swimming", "dancing"); empty if nothing notable.
- caption: one plain sentence describing the photo, starting with the main subject.
{context}"""

SCHEMA_C = {
    "type": "object",
    "required": ["caption", "keywords"],
    "properties": {
        "caption": {"type": "string"},
        "keywords": {"type": "array", "items": {"type": "string"}, "maxItems": 8},
    },
}

PROMPT_C = """Look at this photo from a personal family/travel library.
{context}

Step 1: write one sentence describing who or what is in the photo, what is happening, and where.
Step 2: list 3 to 8 keywords someone would type into a search box to find this exact photo later. Use the setting, the event or occasion, the main subjects (people as "baby", "child", "family", "couple", "group", "crowd"; animals by species), and at most two activities. Each keyword is a lowercase, singular noun or noun phrase of at most two words, or a single -ing verb. Use one word per idea and the most common word for it. Never use colours, clothing, lighting, moods, "indoor", "outdoor", "people", or numbers.

Return JSON only: {{"caption": "...", "keywords": ["...", "..."]}}"""

SCHEMA_D = {
    "type": "object",
    "required": ["caption", "keywords", "text"],
    "properties": {
        "caption": {"type": "string"},
        "keywords": {"type": "array", "items": {"type": "string"}, "maxItems": 10},
        "text": {"type": "array", "items": {"type": "string"}, "maxItems": 4},
    },
}

PROMPT_D = """Look at this photo from a personal family/travel library so it can be found later by searching.
{context}

Return JSON only: {{"caption": "...", "keywords": ["...", "..."], "text": ["..."]}}

caption: one plain sentence saying who or what is in the photo, what is happening, and where.

keywords: 3 to 10 words someone would type into a search box to find this photo. Include, when they apply:
- the setting (beach, kitchen, forest, parking lot, conference room, ...);
- the event or occasion (wedding, birthday, conference, festival, breakfast, ...);
- the main subjects: people as "baby", "child", "man", "woman", "couple", "family", "group" or "crowd"; animals by species;
- specific things that stand out, named precisely ("griddle", "crab claw", "carousel", "pickup truck");
- at most two activities, as single -ing words ("eating", "sliding").
Each keyword is a lowercase, singular, everyday noun or noun phrase of at most two words. Use one word per idea, the most specific common word. Mention clothing only when it is the point (wedding dress, costume, uniform). Never use colours, lighting, moods, "indoor", "outdoor", "people", numbers, or photo words like "selfie" or "close-up" unless the photo is one.

text: up to 4 proper names that are clearly readable in the photo: the name of a business, brand, product, band, place, event or organisation (for example "Keller Williams Realty", "Yamaha", "Epcot"). Only names: not sentences, phrases, dates, slogans or ordinary words. Copy them as written. Leave the list empty when there is no readable name, and never guess."""

# name -> (prompt kind, max edge)
VARIANTS = {
    "current@1920": ("current", 1920),
    "A@1920": ("A", 1920),
    "B@1920": ("B", 1920),
    "B@1280": ("B", 1280),
    "B@1024": ("B", 1024),
    "C@1920": ("C", 1920),
    "D@1280": ("D", 1280),
}

# ---------------------------------------------------------------- keyword clean-up

STOPLIST = {"indoor", "outdoor", "indoors", "outdoors", "daytime", "nighttime", "people", "person", "casual wear",
            "relaxed", "lighting", "photo", "photograph", "picture", "image", "background", "scene", "moment",
            "happy", "smiling", "fun", "candid", "posing", "pose"}
SYNONYMS = {"live music": "concert", "gig": "concert", "performance": "concert", "show": "concert",
            "kid": "child", "kids": "child", "toddler": "child", "puppy": "dog", "kitten": "cat",
            "infant": "baby", "friends": "friend", "seaside": "beach", "shore": "beach", "ocean": "sea"}
IRREGULAR = {"children": "child", "people": "people", "men": "man", "women": "woman", "feet": "foot", "teeth": "tooth",
             "mice": "mouse", "geese": "goose", "fish": "fish", "sheep": "sheep", "deer": "deer", "glasses": "glasses",
             "dishes": "dish", "boxes": "box", "buses": "bus", "leaves": "leaf", "knives": "knife", "wolves": "wolf",
             "sunglasses": "sunglasses", "gras": "gras", "jeans": "jeans", "pants": "pants", "shorts": "shorts",
             "scissors": "scissors", "binoculars": "binoculars", "series": "series", "species": "species",
             "news": "news", "clothes": "clothes", "stairs": "stairs", "goggles": "goggles"}
# Readable-text entries starting with these are phrases, not names.
TEXT_STOP = {"the", "a", "an", "what", "how", "when", "where", "why", "who", "go", "now", "me", "my", "you", "your",
             "we", "our", "is", "are", "to", "of", "in", "on", "for", "and", "this", "that", "it", "s"}
LATIN = re.compile(r"^[a-z][a-z0-9' -]*$")
NUMBER = re.compile(r"^(\d+|one|two|three|four|five|six|seven|eight|nine|ten|several|many|multiple)\b")


COLOURS = {"red", "orange", "yellow", "green", "blue", "purple", "pink", "brown", "black", "white", "gray", "grey",
           "beige", "tan", "teal", "turquoise", "gold", "golden", "silver", "colorful", "colourful"}


def singular(word):
    if word.endswith("'s"):
        return word
    if word in IRREGULAR:
        return IRREGULAR[word]
    if word.endswith("sses"):
        return word[:-2]
    if len(word) <= 3 or word.endswith(("ss", "us", "is", "ics")):
        return word
    if word.endswith("ies") and len(word) > 4:
        return word[:-3] + "y"
    if word.endswith(("ches", "shes", "xes")):
        return word[:-2]
    if word.endswith("s"):
        return word[:-1]
    return word


def normalise(words, limit=8):
    out = []
    for raw in words:
        k = re.sub(r"\s+", " ", raw.strip().strip(".").lower())
        if not k or not LATIN.match(k) or NUMBER.match(k):
            continue
        parts = k.split(" ")
        if len(parts) > 2 or parts[0] in COLOURS:
            continue
        parts[-1] = singular(parts[-1])
        k = " ".join(parts)
        k = SYNONYMS.get(k, k)
        if k in STOPLIST or k in out:
            continue
        out.append(k)
    return out[:limit]


def people_word(n):
    if n == 2:
        return "couple"
    if 3 <= n <= 9:
        return "group"
    if n >= 10:
        return "crowd"
    return None


def keywords_for(kind, text):
    """(keywords, caption, raw_parse_ok) from the model's reply."""
    if kind in ("current", "A"):
        words = [w for w in text.replace("\n", ",").split(",")]
        if kind == "current":  # what phototag writes today: lowercased, trimmed, no other clean-up
            return [w.strip().lower() for w in words if w.strip()][:8], None, True
        return normalise(words), None, True
    try:
        obj = json.loads(text)
    except json.JSONDecodeError:
        return [], None, False
    if kind == "B":
        words = []
        if obj.get("setting") and not str(obj["setting"]).startswith("other"):
            words.append(obj["setting"])
        if obj.get("event") and obj["event"] != "none":
            words.append(obj["event"])
        pw = people_word(int(obj.get("people") or 0))
        if pw:
            words.append(pw)
        words += list(obj.get("subjects") or []) + list(obj.get("activities") or [])
        return normalise(words), obj.get("caption"), True
    kws = normalise(obj.get("keywords") or [], limit=10)
    if kind == "D":  # readable names: kept whole (up to 4 words), not singularised
        seen = {singular(k.split(" ")[-1]) if " " not in k else k for k in kws} | set(kws)
        for t in obj.get("text") or []:
            t = re.sub(r"\s+", " ", str(t).strip().lower())
            if not t or not LATIN.match(t) or len(t.split()) > 4 or len(t) < 3:
                continue
            if t.split()[0] in TEXT_STOP or t in STOPLIST:
                continue
            words = t.split()
            if " ".join(words[:-1] + [singular(words[-1])]) in kws or t in kws:
                continue  # already a keyword, e.g. "dermatology associate" vs "dermatology associates"
            kws.append(t)
    return kws, obj.get("caption"), True

# ---------------------------------------------------------------- photos


def walk(root):
    for d, dirs, files in os.walk(root):
        dirs[:] = sorted(x for x in dirs if x not in IGNORE_DIRS and not x.startswith("."))
        for f in sorted(files):
            if os.path.splitext(f)[1].lower() in EXTENSIONS:
                yield os.path.join(d, f)


def cmd_sample(a):
    """A plain random sample of the whole library, so it looks like the bulk run will."""
    rng = random.Random(a.seed)
    photos = list(walk(a.root))
    chosen = rng.sample(photos, min(a.n, len(photos)))
    json.dump({"root": a.root, "photos": chosen}, open(a.sample, "w"), indent=1)
    print(f"{len(chosen)} of {len(photos)} photos -> {a.sample}")


def taken(img):
    try:
        v = img.getexif().get_ifd(0x8769).get(36867) or img.getexif().get(306)
        return v[:7].replace(":", "-") if v else None
    except Exception:
        return None


def prepare(path, edge):
    img = Image.open(path)
    date = taken(img)
    img = ImageOps.exif_transpose(img).convert("RGB")
    if max(img.size) > edge:
        img.thumbnail((edge, edge), Image.LANCZOS)
    buf = io.BytesIO()
    img.save(buf, "JPEG", quality=90)
    return buf.getvalue(), date


def context_line(root, path, date):
    folder = os.path.relpath(os.path.dirname(path), root)
    parts = [f"Folder: {folder}."]
    if date:
        parts.append(f"Taken: {date}.")
    return " ".join(parts) + " These are facts from the file; use them only to help with the event or place, and never tag something you cannot see."


def request(url, model, prompt, jpeg, schema, deterministic):
    body = {
        "model": model,
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": prompt},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64," + base64.b64encode(jpeg).decode()}},
        ]}],
    }
    if deterministic:  # the candidates; "current" keeps phototag's present settings (the model's defaults)
        body["temperature"] = 0
    if schema is not None:
        body["response_format"] = {"type": "json_schema", "json_schema": {"name": "tags", "schema": schema}}
    req = urllib.request.Request(url.rstrip("/") + "/chat/completions", data=json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=300) as r:
        return json.load(r)


def cmd_run(a):
    sample = json.load(open(a.sample))
    root = sample["root"]
    done = set()
    if os.path.exists(a.results):
        for line in open(a.results):
            r = json.loads(line)
            done.add((r["path"], r["variant"]))
    variants = [v for v in VARIANTS if not a.only or v in a.only.split(",")]
    total = len(sample["photos"]) * len(variants)
    n = len([1 for p in sample["photos"] for v in variants if (p, v) in done])
    with open(a.results, "a") as out:
        for path in sample["photos"]:
            for v in variants:
                if (path, v) in done:
                    continue
                kind, edge = VARIANTS[v]
                try:
                    jpeg, date = prepare(path, edge)
                except Exception as e:  # a damaged file: record it and move on
                    rec = {"path": path, "variant": v, "seconds": 0, "prompt_tokens": None, "raw": "",
                           "keywords": [], "caption": None, "parsed": False, "error": f"unreadable image: {e}"}
                    out.write(json.dumps(rec) + "\n")
                    n += 1
                    print(f"[{n}/{total}] {v:13} unreadable image: {path}", flush=True)
                    continue
                ctx = context_line(root, path, date)
                if kind == "current":
                    prompt, schema = CURRENT, None
                elif kind == "A":
                    prompt, schema = PROMPT_A, None
                elif kind == "B":
                    prompt, schema = PROMPT_B.format(schema=json.dumps(SCHEMA_B), context=ctx), SCHEMA_B
                elif kind == "C":
                    prompt, schema = PROMPT_C.format(context=ctx), SCHEMA_C
                else:
                    prompt, schema = PROMPT_D.format(context=ctx), SCHEMA_D
                t0 = time.time()
                try:
                    resp = request(a.url, a.model, prompt, jpeg, schema, kind != "current")
                    text = resp["choices"][0]["message"]["content"].strip()
                    usage = resp.get("usage", {})
                    err = None
                except Exception as e:  # keep going; the page shows the error
                    text, usage, err = "", {}, f"{type(e).__name__}: {e}"
                secs = round(time.time() - t0, 1)
                kws, caption, ok = keywords_for(kind, text) if not err else ([], None, False)
                rec = {"path": path, "variant": v, "seconds": secs, "prompt_tokens": usage.get("prompt_tokens"),
                       "raw": text, "keywords": kws, "caption": caption, "parsed": ok, "error": err}
                out.write(json.dumps(rec) + "\n")
                out.flush()
                n += 1
                print(f"[{n}/{total}] {v:13} {secs:5.1f}s  {', '.join(kws) or err or 'UNPARSED'}", flush=True)


def load_results(path):
    res = {}
    for line in open(path):
        r = json.loads(line)
        res[(r["path"], r["variant"])] = r
    return res


def cmd_reparse(a):
    out = []
    for line in open(a.results):
        r = json.loads(line)
        if not r["error"]:
            r["keywords"], r["caption"], r["parsed"] = keywords_for(VARIANTS[r["variant"]][0], r["raw"])
        out.append(json.dumps(r) + "\n")
    open(a.results, "w").writelines(out)
    print(f"re-derived keywords for {len(out)} results")


def cmd_stats(a):
    res = load_results(a.results)
    by = defaultdict(list)
    for (_, v), r in res.items():
        by[v].append(r)
    print(f"{'variant':14} {'n':>3} {'sec/photo':>9} {'tokens':>7} {'kw/photo':>8} {'distinct':>8} {'failed':>6}")
    for v in VARIANTS:
        rs = by.get(v, [])
        if not rs:
            continue
        vocab = Counter(k for r in rs for k in r["keywords"])
        ok = [r for r in rs if not r["error"]]
        print(f"{v:14} {len(rs):3} {sum(r['seconds'] for r in ok)/max(1,len(ok)):9.1f} "
              f"{sum(r['prompt_tokens'] or 0 for r in ok)//max(1,len(ok)):7} "
              f"{sum(len(r['keywords']) for r in rs)/len(rs):8.1f} {len(vocab):8} "
              f"{sum(1 for r in rs if r['error'] or not r['parsed']):6}")
    # How much each lower resolution agrees with B@1920.
    for low in ("B@1280", "B@1024"):
        pairs = [(res[(p, "B@1920")], res[(p, low)]) for (p, v) in res if v == low and (p, "B@1920") in res]
        if pairs:
            j = [len(set(x["keywords"]) & set(y["keywords"])) / max(1, len(set(x["keywords"]) | set(y["keywords"]))) for x, y in pairs]
            print(f"{low} vs B@1920: mean keyword overlap {sum(j)/len(j):.0%} over {len(pairs)} photos")


def thumb_data(path, edge=640):
    img = ImageOps.exif_transpose(Image.open(path)).convert("RGB")
    img.thumbnail((edge, edge), Image.LANCZOS)
    buf = io.BytesIO()
    img.save(buf, "JPEG", quality=80)
    return "data:image/jpeg;base64," + base64.b64encode(buf.getvalue()).decode()


def cmd_page(a):
    sample = json.load(open(a.sample))
    res = load_results(a.results)
    rng = random.Random(7)
    rows = []
    for i, path in enumerate(sample["photos"]):
        variants = [v for v in VARIANTS if (path, v) in res and (not a.variants or v in a.variants.split(","))]
        if not variants:
            continue
        rng.shuffle(variants)
        cards = []
        for j, v in enumerate(variants):
            r = res[(path, v)]
            chips = "".join(f"<span class=chip>{html.escape(k)}</span>" for k in r["keywords"]) or \
                f"<span class=err>{html.escape(r['error'] or 'could not read the reply')}</span>"
            cap = f"<p class=cap>{html.escape(r['caption'])}</p>" if r.get("caption") else ""
            cards.append(f"""<label class=card data-v="{html.escape(v)}"><input type=radio name="p{i}" value="{html.escape(v)}">
<div class=opt>#{j + 1} <span class=vname>{html.escape(v)} · {r['seconds']}s</span></div><div>{chips}</div>{cap}</label>""")
        rel = os.path.relpath(path, sample["root"])
        try:
            src = thumb_data(path)
        except Exception:
            src = ""
        rows.append(f"""<section data-photo="{html.escape(rel)}"><div class=photo><img loading=lazy src="{src}" alt="(unreadable image)">
<div class=path>{html.escape(rel)}</div></div><div class=cards>{''.join(cards)}</div></section>""")
    page = PAGE.replace("{ROWS}", "\n".join(rows)).replace("{N}", str(len(rows))).replace("{KEY}", html.escape(os.path.basename(a.out)))
    open(a.out, "w").write(page)
    print(f"{len(rows)} photos -> {a.out}")


PAGE = """<!doctype html><html lang=en><head><meta charset=utf-8><title>phototag prompt comparison</title>
<style>
body{font:15px/1.45 system-ui,sans-serif;margin:0;background:#fafafa;color:#1d1d1f}
header{position:sticky;top:0;background:#fff;border-bottom:1px solid #e3e3e6;padding:.7rem 1.2rem;display:flex;gap:1rem;align-items:center;z-index:2}
section{display:grid;grid-template-columns:420px 1fr;gap:1rem;padding:1rem 1.2rem;border-bottom:1px solid #e3e3e6}
.photo img{width:100%;border-radius:6px}.path{color:#6b6b70;font-size:.8rem;word-break:break-all}
.cards{display:grid;grid-template-columns:repeat(auto-fill,minmax(260px,1fr));gap:.6rem;align-content:start}
.card{display:block;background:#fff;border:2px solid #e3e3e6;border-radius:8px;padding:.6rem .7rem;cursor:pointer}
.card:has(input:checked){border-color:#2f6fde;background:#f0f5ff}.card input{display:none}
.opt{font-weight:600;font-size:.85rem;margin-bottom:.3rem}.vname{display:none;color:#6b6b70;font-weight:400}
body.reveal .vname{display:inline}
.chip{display:inline-block;background:#eef1f6;border-radius:999px;padding:.05rem .55rem;margin:.12rem .15rem 0 0;font-size:.88rem}
.cap{margin:.4rem 0 0;color:#444;font-size:.88rem}.err{color:#c4372f}
button{font:inherit;padding:.3rem .8rem;border:1px solid #ccc;border-radius:6px;background:#fff;cursor:pointer}
#score{color:#6b6b70}
</style></head><body>
<header><strong>Which tags would you rather search by?</strong><span id=score></span>
<button onclick="document.body.classList.toggle('reveal')">Show/hide names</button>
<button onclick="exportPicks()">Export picks</button></header>
{ROWS}
<script>
const KEY = "phototag-compare:{KEY}";
const picks = JSON.parse(localStorage.getItem(KEY) || "{}");
document.querySelectorAll("section").forEach((s, i) => {
  const p = s.dataset.photo;
  if (picks[p]) { const r = s.querySelector(`input[value="${CSS.escape(picks[p])}"]`); if (r) r.checked = true; }
  s.addEventListener("change", e => { picks[p] = e.target.value; localStorage.setItem(KEY, JSON.stringify(picks)); score(); });
});
function score() {
  const c = {}; Object.values(picks).forEach(v => c[v] = (c[v] || 0) + 1);
  const shown = document.body.classList.contains("reveal");
  document.getElementById("score").textContent = `${Object.keys(picks).length} of {N} picked` +
    (shown ? " · " + Object.entries(c).sort((a, b) => b[1] - a[1]).map(([v, n]) => `${v}: ${n}`).join(", ") : "");
}
document.querySelector("header button").addEventListener("click", score);
function exportPicks() {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([JSON.stringify(picks, null, 1)], {type: "application/json"}));
  a.download = "picks.json"; a.click();
}
score();
</script></body></html>"""


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("sample"); s.add_argument("root"); s.add_argument("sample")
    s.add_argument("--n", type=int, default=50); s.add_argument("--seed", type=int, default=1)
    r = sub.add_parser("run"); r.add_argument("sample"); r.add_argument("results")
    r.add_argument("--url", default="http://localhost:11434/v1"); r.add_argument("--model", default="qwen3-vl:32b-instruct")
    r.add_argument("--only")
    p = sub.add_parser("page"); p.add_argument("sample"); p.add_argument("results"); p.add_argument("out")
    p.add_argument("--variants", help="comma-separated: only these, e.g. D@1280,C@1920")
    t = sub.add_parser("stats"); t.add_argument("results")
    rp = sub.add_parser("reparse", help="re-derive keywords from the stored replies after changing the clean-up")
    rp.add_argument("results")
    a = ap.parse_args()
    {"sample": cmd_sample, "run": cmd_run, "page": cmd_page, "stats": cmd_stats, "reparse": cmd_reparse}[a.cmd](a)


if __name__ == "__main__":
    main()
