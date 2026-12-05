#!/bin/bash
set -e
f=android/build.gradle.kts
grep -q 'compileSdk = 36' $f
grep -q 'targetSdk = 36' $f
grep -q 'minSdk = 26' $f
grep -Eq 'com\.android\.application"\) version "8\.9\.' $f
grep -Eq 'gradle-(8\.1[1-9]|8\.[2-9][0-9]|9)[0-9.]*-bin' gradle/wrapper/gradle-wrapper.properties
echo ok
