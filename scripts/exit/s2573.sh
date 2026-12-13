#!/usr/bin/env bash
# Check coverage of the localized ICC profile label for task 2608.
set -euo pipefail
cd "$(dirname "$0")/../.."

python3 - <<'PY'
import json
import re
from pathlib import Path
from xml.etree import ElementTree

key = "detail_field_icc_profile"
locales = {
    "ar", "bn", "cs", "de", "en", "es", "fr", "hi", "id", "it", "ja", "ko",
    "nl", "pl", "pt-BR", "ru", "th", "tr", "uk", "ur", "vi", "zh-Hans",
}

desktop_locales = set()
for file in Path("kotlin-desktop/src/main/resources").glob("strings*.properties"):
    locale = file.stem.partition("_")[2] or "en"
    desktop_locales.add({"pt_BR": "pt-BR", "zh_CN": "zh-Hans"}.get(locale, locale))
    values = re.findall(rf"^{key}=(.+)$", file.read_text(encoding="utf-8"), re.M)
    assert len(values) == 1 and values[0].strip(), (file, key)
assert locales <= desktop_locales, locales - desktop_locales

android_locales = set()
for file in Path("android/src/main/res").glob("values*/strings.xml"):
    locale = file.parent.name[len("values"):].lstrip("-") or "en"
    android_locales.add(locale.removeprefix("b+").replace("+", "-"))
    strings = ElementTree.parse(file).getroot()
    entries = strings.findall(f"string[@name='{key}']")
    assert len(entries) == 1 and (entries[0].text or "").strip(), (file, key)
assert locales <= android_locales, locales - android_locales

for path in (
    "macos/ReelVault/Resources/Localizable.xcstrings",
    "ios/ReelVaultiOS/Localizable.xcstrings",
):
    catalog = json.loads(Path(path).read_text(encoding="utf-8"))
    entry = catalog["strings"]["Color profile"]
    for locale in locales - {catalog["sourceLanguage"]}:
        assert entry["localizations"][locale]["stringUnit"]["value"].strip(), (path, locale)

print("ICC-PROFILE-LOCALES-OK")
PY
