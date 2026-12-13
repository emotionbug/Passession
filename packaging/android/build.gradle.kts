// Keep Gradle output under Cargo's target directory, not in the checkout.
val psessBuildDir = providers.gradleProperty("psessBuildDir").get()
layout.buildDirectory.set(file(psessBuildDir))
subprojects {
    layout.buildDirectory.set(file("$psessBuildDir/${project.name}"))
}
