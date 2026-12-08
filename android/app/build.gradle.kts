plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

val cache = rootProject.extra["cache"] as String

android {
    namespace = "io.github.evandro777.fastsync"
    compileSdk { version = release(37) { minorApiLevel = 2 } }

    defaultConfig {
        applicationId = "io.github.evandro777.fastsync"
        minSdk = 30 // "All files access"
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
        ndk { abiFilters += "arm64-v8a" }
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
    implementation("net.java.dev.jna:jna:5.19.1@aar") // what the UniFFI bindings call through
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}
