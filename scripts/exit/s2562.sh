#!/usr/bin/env bash
# Check coverage of the localized Production labels for task 2603.
set -euo pipefail
cd "$(dirname "$0")/../.."

python3 - <<'PY'
import json
import re
from pathlib import Path
from xml.etree import ElementTree

keys = {
    "detail_section_production",
    "detail_field_scene",
    "detail_field_take",
    "detail_field_nd_filter",
    "detail_field_iris",
    "detail_field_lut",
}
locales = {
    "ar", "bn", "cs", "de", "en", "es", "fr", "hi", "id", "it", "ja", "ko",
    "nl", "pl", "pt-BR", "ru", "th", "tr", "uk", "ur", "vi", "zh-Hans",
}

desktop_locales = set()
for file in Path("kotlin-desktop/src/main/resources").glob("strings*.properties"):
    locale = file.stem.partition("_")[2] or "en"
    desktop_locales.add({"pt_BR": "pt-BR", "zh_CN": "zh-Hans"}.get(locale, locale))
    for key in keys:
        values = re.findall(rf"^{key}=(.+)$", file.read_text(encoding="utf-8"), re.M)
        assert len(values) == 1 and values[0].strip(), (file, key)
assert locales <= desktop_locales, locales - desktop_locales

android_locales = set()
for file in Path("android/src/main/res").glob("values*/strings.xml"):
    locale = file.parent.name[len("values"):].lstrip("-") or "en"
    android_locales.add(locale.removeprefix("b+").replace("+", "-"))
    strings = ElementTree.parse(file).getroot()
    for key in keys:
        entries = strings.findall(f"string[@name='{key}']")
        assert len(entries) == 1 and (entries[0].text or "").strip(), (file, key)
assert locales <= android_locales, locales - android_locales

for path in (
    "macos/ReelVault/Resources/Localizable.xcstrings",
    "ios/ReelVaultiOS/Localizable.xcstrings",
):
    catalog = json.loads(Path(path).read_text(encoding="utf-8"))
    for label in ("Production", "Scene", "Take", "ND filter", "Iris", "LUT"):
        translations = catalog["strings"][label]["localizations"]
        for locale in locales - {catalog["sourceLanguage"]}:
            assert translations[locale]["stringUnit"]["value"].strip(), (path, label, locale)

print("PRODUCTION-LOCALES-OK")
PY
