plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

val cache = rootProject.extra["cache"] as String

// The desktop's version: the tag check in CI then makes the APK match its tag. Minor and patch stay below 100.
val appVersion = file("../../Cargo.toml").readLines().first { it.startsWith("version") }.substringAfter('"').substringBefore('"')
val (major, minor, patch) = appVersion.substringBefore('-').split('.').map { it.toInt() }

// Only from the environment, never from a file in the repo. Without it a release build is unsigned: CI refuses that.
val keystore = System.getenv("FASTSYNC_KEYSTORE")

android {
    namespace = "io.github.evandro777.fastsync"
    compileSdk { version = release(37) { minorApiLevel = 2 } }

    defaultConfig {
        applicationId = "io.github.evandro777.fastsync"
        minSdk = 30 // "All files access"
        targetSdk = 36
        versionCode = major * 10000 + minor * 100 + patch
        versionName = appVersion
        ndk { abiFilters += "arm64-v8a" }
    }
    signingConfigs {
        if (keystore != null) {
            create("release") {
                storeFile = file(keystore)
                storePassword = System.getenv("FASTSYNC_KEYSTORE_PASSWORD")
                keyAlias = "fastsync"
                keyPassword = System.getenv("FASTSYNC_KEYSTORE_PASSWORD")
            }
        }
    }
    buildTypes {
        release {
            signingConfig = signingConfigs.findByName("release")
            // The UniFFI bindings and JNA find the native library by reflection: R8 without keep rules would break the
            // app at launch, not at build time.
            isMinifyEnabled = false
        }
    }
    // Extracted at install, so librclone.so is a real file that can be run.
    packaging { jniLibs { useLegacyPackaging = true } }
    buildFeatures { compose = true }
    sourceSets["main"].jniLibs.directories.add("$cache/jniLibs")
    sourceSets["main"].kotlin.directories.add("$cache/uniffi")
}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.12.00"))
    implementation("androidx.compose.material3:material3")
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.work:work-runtime:2.12.0")
    implementation("net.java.dev.jna:jna:5.19.1@aar") // what the UniFFI bindings call through
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}
