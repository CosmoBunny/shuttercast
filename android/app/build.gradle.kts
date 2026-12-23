plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "app.shuttercast"
    compileSdk = 35

    defaultConfig {
        applicationId = "app.shuttercast"
        minSdk = 28
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
        debug {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }
}

val rustTargets = mapOf("arm64-v8a" to "aarch64-linux-android")

fun ndkHome(): String {
    System.getenv("ANDROID_NDK_HOME")?.let { return it }
    val sdk = System.getenv("ANDROID_HOME")
        ?: System.getenv("ANDROID_SDK_ROOT")
        ?: error("set ANDROID_HOME or ANDROID_NDK_HOME")
    val installed = file("$sdk/ndk").listFiles()
        ?.filter { it.isDirectory }
        ?.maxByOrNull { it.name }
        ?: error("install the Android NDK with sdkmanager")
    return installed.absolutePath
}

val cargoBuild by tasks.registering {
    val output = layout.buildDirectory.dir("rust")
    outputs.dir(output)
    doLast {
        val ndk = ndkHome()
        val host = if (System.getProperty("os.name").startsWith("Mac")) "darwin-x86_64" else "linux-x86_64"
        rustTargets.forEach { (_, target) ->
            val toolchain = "$ndk/toolchains/llvm/prebuilt/$host/bin"
            val clang = "$toolchain/${target}26-clang"
            val key = target.replace('-', '_')
            project.exec {
                workingDir = rootProject.projectDir.resolve("..")
                environment("CARGO_TARGET_" + target.uppercase().replace('-', '_') + "_LINKER", clang)
                environment("CC_$key", clang)
                environment("AR_$key", "$toolchain/llvm-ar")
                environment("RANLIB_$key", "$toolchain/llvm-ranlib")
                commandLine(
                    System.getenv("CARGO") ?: "cargo",
                    "build",
                    "--release",
                    "-p",
                    "shuttercast-android",
                    "--target",
                    target,
                    "--target-dir",
                    output.get().asFile.absolutePath,
                )
            }
        }
    }
}

val copyNativeLibraries by tasks.registering {
    dependsOn(cargoBuild)
    val output = layout.buildDirectory.dir("rust")
    val destination = layout.projectDirectory.dir("src/main/jniLibs")
    outputs.dir(destination)
    doLast {
        rustTargets.forEach { (abi, target) ->
            val library = output.get().asFile.resolve("$target/release/libshuttercast_android.so")
            val abiDirectory = destination.get().asFile.resolve(abi)
            abiDirectory.mkdirs()
            library.copyTo(abiDirectory.resolve(library.name), overwrite = true)
        }
    }
}

tasks.named("preBuild") {
    dependsOn(copyNativeLibraries)
}
