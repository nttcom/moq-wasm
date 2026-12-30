pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
    // One set of versions: a composite build needs the same plugins in both builds.
    versionCatalogs {
        create("libs") { from(files("../../sdk/kotlin/gradle/libs.versions.toml")) }
    }
}

rootProject.name = "moqwasm-android-example"
include(":app")

// The SDK from this checkout instead of a release.
includeBuild("../../sdk/kotlin") {
    dependencySubstitution {
        substitute(module("com.nttcom.moqwasm:moqwasm")).using(project(":moqwasm"))
    }
}
