import java.util.zip.ZipFile

plugins {
    alias(libs.plugins.android.library)
    alias(libs.plugins.kotlin.android)
    `maven-publish`
}

// UniFFI 0.33 generates `AutoCloseable` with `override fun close() { destroy() }`
// on every object, which clashes with the exported `close` methods of these
// objects. Copy the bindings into the build directory without that member;
// their own `close` remains and `destroy()` still drops the object.
val fixGeneratedBindings = tasks.register<FixGeneratedBindings>("fixGeneratedBindings") {
    inputFile.set(layout.projectDirectory.file("src/main/generated/com/nttcom/moqwasm/ffi/moq_wasm_mobile.kt"))
    outFile.set(layout.buildDirectory.file("generated-sources/uniffi/com/nttcom/moqwasm/ffi/moq_wasm_mobile.kt"))
}

tasks.withType<org.jetbrains.kotlin.gradle.tasks.KotlinCompile>().configureEach {
    dependsOn(fixGeneratedBindings)
}

android {
    namespace = "com.nttcom.moqwasm"
    compileSdk = 36

    defaultConfig {
        minSdk = 29
        consumerProguardFiles("consumer-rules.pro")
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets {
        getByName("main") {
            java.srcDir(layout.buildDirectory.dir("generated-sources/uniffi"))
        }
    }

    // android.util.Log does nothing in JVM unit tests instead of throwing.
    testOptions.unitTests.isReturnDefaultValues = true

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    kotlin {
        compilerOptions {
            jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
        }
    }
}

// Publishing: the files of one `mobile-sdk-v<version>` GitHub Release.
// The Swift SDK has the same version.
val sdkVersion = Regex("(?m)^version = \"(.+)\"$")
    .find(rootDir.resolve("../mobile/Cargo.toml").readText())!!
    .groupValues[1]

android {
    publishing {
        singleVariant("release") {
            withSourcesJar()
        }
    }
}

publishing {
    publications {
        register<MavenPublication>("release") {
            groupId = "com.nttcom.moqwasm"
            artifactId = "moqwasm"
            version = sdkVersion
            afterEvaluate { from(components["release"]) }
            pom {
                name.set("moqwasm")
                description.set("MoQT SDK for Android")
                licenses { license { name.set("MIT") } }
            }
        }
    }
    repositories {
        maven {
            name = "releaseAssets"
            url = uri(layout.buildDirectory.dir("release-repository"))
        }
    }
}

tasks.matching { it.name == "sourceReleaseJar" }.configureEach {
    dependsOn(fixGeneratedBindings)
}

// Copies the files to upload, flat, into build/release-assets.
tasks.register<Sync>("releaseAssets") {
    dependsOn("publishReleasePublicationToReleaseAssetsRepository")
    from(layout.buildDirectory.dir("release-repository/com/nttcom/moqwasm/moqwasm/$sdkVersion")) {
        exclude("*.md5", "*.sha1", "*.sha256", "*.sha512")
    }
    into(layout.buildDirectory.dir("release-assets"))
}

// The build of an AAR without one of the ABIs fails.
tasks.withType<com.android.build.gradle.tasks.BundleAar>().configureEach {
    doLast {
        ZipFile(archiveFile.get().asFile).use { aar ->
            for (abi in listOf("arm64-v8a", "armeabi-v7a", "x86_64")) {
                checkNotNull(aar.getEntry("jni/$abi/libmoq_wasm_mobile.so")) {
                    "the AAR has no $abi library; run sdk/mobile/build-android.sh"
                }
            }
        }
    }
}

abstract class FixGeneratedBindings : DefaultTask() {
    @get:InputFile
    abstract val inputFile: RegularFileProperty

    @get:OutputFile
    abstract val outFile: RegularFileProperty

    @TaskAction
    fun fix() {
        var text = inputFile.get().asFile.readText()
        val closeBlock = "    @Synchronized\n    override fun close() {\n        this.destroy()\n    }\n"
        val names = listOf(
            "BroadcastWatch", "CatalogStream", "FollowedTrack", "KeyRotationWatch", "LocalBroadcast", "LogStream",
            "PlayerEngine", "RemoteEventTimeline", "Session", "Subscription", "TrackWriter",
        )
        for (name in names) {
            val declaration = "open class $name: Disposable, AutoCloseable,"
            val start = text.indexOf(declaration)
            check(start >= 0) { "unexpected generated declaration for $name" }
            text = text.replace(declaration, "open class $name: Disposable,")
            val blockStart = text.indexOf(closeBlock, start)
            check(blockStart >= 0) { "unexpected generated close() for $name" }
            text = text.removeRange(blockStart, blockStart + closeBlock.length)
        }
        val out = outFile.get().asFile
        out.parentFile.mkdirs()
        out.writeText(text)
    }
}

dependencies {
    api(libs.jna) { artifact { type = "aar" } }
    api(libs.kotlinx.coroutines.android)
    implementation(libs.camerax.core)
    implementation(libs.camerax.camera2)
    implementation(libs.camerax.lifecycle)
    implementation(libs.androidx.lifecycle.runtime)

    testImplementation(libs.junit)

    androidTestImplementation(libs.junit)
    androidTestImplementation(libs.androidx.test.junit)
    androidTestImplementation(libs.androidx.test.runner)
    androidTestImplementation(libs.androidx.test.rules)
}
