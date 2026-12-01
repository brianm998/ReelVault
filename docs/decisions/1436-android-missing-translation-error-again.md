# 1436: Missing Android translations are a lint error again (task 1452)

Status: DECIDED. Ends the temporary downgrade of decision 1418.

## Context

40 keys of `android/src/main/res/values/strings.xml` were missing from some or all of the 21
`values-*/strings.xml` files.

## Decision

- Add the missing keys to every locale, with the English format placeholders. `id`, `ja`, `ko`,
  `th`, `vi` and `zh` also gained the `one` plural item where English has it and they did not.
- Remove `warning += "MissingTranslation"` and its comment from `android/build.gradle.kts`.
- Remove the comments saying `app_name` is omitted, since every locale now lists it. These are the
  only lines removed from the string files; no existing translation changed.

## Verified

A script compared the files with the English one: no key or plural quantity is missing, the added
items have the same format placeholders, and no earlier item changed or disappeared. Every file
passes `xmllint --noout`.

## Not verified

- `./gradlew :android:lintDebug` was not run: decision 1418 records that the lint jars are not
  cached on the development Mac. The first Android CI run after landing is the check.
- The translations are machine-written. No native speaker has reviewed them.
