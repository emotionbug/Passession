// Android packaging for the Rust GUI. `cargo xtask build-gui android` drives
// this project with a pinned Gradle distribution; it is not a standalone app.
pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

plugins {
    id("com.android.application") version "9.5.3" apply false
    id("com.google.gms.google-services") version "4.6.0" apply false
    // Select the plugin behind AGP's built-in Kotlin without applying it.
    // AGP's default Kotlin 2.2.10 calls Configuration.setVisible, deprecated in Gradle 9.9.
    id("org.jetbrains.kotlin.android") version "2.5.0" apply false
}

dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "psess-sessions"
include(":app")
