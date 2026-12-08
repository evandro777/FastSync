plugins {
    id("com.android.application") version "9.5.3" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.5.0" apply false
}

// Outside the repo, which lives in Dropbox: see build.sh.
val cache = (System.getenv("XDG_CACHE_HOME") ?: "${System.getProperty("user.home")}/.cache") + "/fastsync-android"
layout.buildDirectory.set(file("$cache/gradle/root"))
subprojects {
    layout.buildDirectory.set(file("$cache/gradle/${project.name}"))
}
extra["cache"] = cache
