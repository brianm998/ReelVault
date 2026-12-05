# 1640: Android targets API 36

Decision: compileSdk = targetSdk = 36, minSdk stays 26; AGP 8.9.1 and Gradle 8.11.1
(the minimum AGP 8.9 needs). Kotlin 1.9.22 and the Compose compiler are unchanged.
API 36 was taken as Play's minimum (the failed run logs were not read here).

## Checked (by reading)
- Edge-to-edge: MainActivity.kt:18-20 already calls enableEdgeToEdge() and
  setDecorFitsSystemWindows(false), so the enforcement changes little.
- VideoPlayer.kt:214-221 system-bar handling: no change needed.
- Manifest has no orientation or resizability restrictions, so the Android 16
  large-screen override does not apply.

## Not verified
- Gradle cannot run on this Mac; android-ci (compileDebugKotlin, testDebugUnitTest,
  lintDebug) is the build check. Runtime behaviour on an API 36 device was not tested.
- The Play upload itself, until a new tag is pushed.
