import org.gradle.api.publish.maven.tasks.PublishToMavenRepository

plugins {
    id("com.android.library") version "9.3.0"
    id("maven-publish")
}

group = "com.synonym"
version = providers.gradleProperty("version").get()
val workspacePackage = rootProject.file("../../../Cargo.toml").readText()
    .substringAfter("[workspace.package]\n", "").substringBefore("\n[")
check(workspacePackage.lineSequence().contains("version = \"$version\"")) {
    "Android version $version must match the workspace package version in Cargo.toml"
}

android {
    namespace = "com.synonym.paykit"
    compileSdk = 36
    defaultConfig {
        minSdk = 28
        consumerProguardFiles("consumer-rules.pro")
    }
    sourceSets {
        getByName("main").kotlin.directories.add("src/main/generated/kotlin")
    }
    buildTypes.getByName("release") {
        proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
    }
    publishing.singleVariant("release") {
        withSourcesJar()
    }
}

dependencies {
    api("net.java.dev.jna:jna:5.17.0@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}

val nativeDebugSymbols = rootProject.file("../../dist/android/native-debug-symbols.zip")

// Only libraries and bindings that paykit-ffi/build_android.sh put in place are packaged: the
// bindings must carry the line prepare-bindings.py writes first.
val checkBindings = tasks.register("checkBindings") {
    val main = layout.projectDirectory.dir("src/main")
    doLast {
        val libraries = listOf("arm64-v8a", "armeabi-v7a", "x86_64").map { "jniLibs/$it/libpaykit.so" }
        val kotlin = "generated/kotlin/com/synonym/paykit/paykit.kt"
        for (path in libraries + kotlin) {
            check(main.file(path).asFile.length() > 0) { "Missing $path. Run paykit-ffi/build_android.sh." }
        }
        check(nativeDebugSymbols.length() > 0) {
            "Missing paykit-ffi/dist/android/native-debug-symbols.zip. Run paykit-ffi/build_android.sh."
        }
        val first = main.file(kotlin).asFile.useLines { it.firstOrNull() }
        check(first == "// Prepared by paykit-ffi/prepare-bindings.py") {
            "$kotlin was not prepared by prepare-bindings.py. Run paykit-ffi/build_android.sh."
        }
    }
}

tasks.named("preBuild") { dependsOn(checkBindings) }

tasks.withType<PublishToMavenRepository>().configureEach {
    doFirst {
        for (variable in listOf("GITHUB_ACTOR", "GITHUB_TOKEN")) {
            check(!System.getenv(variable).isNullOrBlank()) { "Publishing requires $variable" }
        }
    }
}

afterEvaluate {
    publishing.publications.create<MavenPublication>("maven") {
        artifactId = "paykit-android"
        from(components["release"])
        artifact(nativeDebugSymbols) {
            classifier = "native-debug-symbols"
            extension = "zip"
        }
    }
}

publishing {
    repositories {
        maven {
            name = "GitHubPackages"
            url = uri("https://maven.pkg.github.com/pubky/paykit-rs")
            credentials {
                username = providers.environmentVariable("GITHUB_ACTOR").orNull
                password = providers.environmentVariable("GITHUB_TOKEN").orNull
            }
        }
    }
}
