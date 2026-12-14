plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "io.github.blaiserideout.inkwire"
    compileSdk = 36
    // Pinned so builds are reproducible (F-Droid).
    ndkVersion = "28.2.13676358"

    defaultConfig {
        applicationId = "io.github.blaiserideout.inkwire"
        minSdk = 29
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        ndk { abiFilters += listOf("arm64-v8a") }
        externalNativeBuild {
            cmake {
                arguments += listOf(
                    "-DINKWIRE_WITH_PYROWAVE=ON",
                    "-DANDROID_STL=c++_static",
                )
            }
        }
    }

    // One debug key for every build (CI runners and local machines): with each
    // machine's own ~/.android/debug.keystore, a newer debug APK wouldn't install
    // over an older one ("package conflicts with existing package"). Debug only;
    // this key is public and must never sign a release.
    signingConfigs {
        getByName("debug") {
            storeFile = file("debug.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
    }

    buildTypes {
        debug {
            signingConfig = signingConfigs.getByName("debug")
            // AGP builds a debug variant's native code at -O0, which made tile
            // decoding and the Vulkan/PyroWave recording several times slower.
            // Optimise it (keeping symbols for crash stacks).
            externalNativeBuild { cmake { arguments += "-DCMAKE_BUILD_TYPE=RelWithDebInfo" } }
        }
        release {
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
        // For testing speed on a real tablet: optimised like a release (not
        // debuggable, so ART compiles the Kotlin fully), signed with the public
        // debug key so it installs over a debug build. Not for distribution.
        create("fast") {
            initWith(getByName("release"))
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName("debug")
            matchingFallbacks += listOf("release")
            externalNativeBuild { cmake { arguments += "-DCMAKE_BUILD_TYPE=Release" } }
        }
    }

    externalNativeBuild {
        cmake {
            path = file("src/main/cpp/CMakeLists.txt")
            version = "3.22.1"
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    // No dependency metadata blob in the APK (F-Droid asks for this).
    dependenciesInfo {
        includeInApk = false
        includeInBundle = false
    }

    packaging { jniLibs { useLegacyPackaging = false } }

    // IRawTouchService: the optional raw touchscreen reader that runs under Shizuku.
    buildFeatures { aidl = true; buildConfig = true }
}

kotlin {
    jvmToolchain(17)
}

dependencies {
    // Shizuku (Apache-2.0, built from source on Maven Central): optional, for reading the
    // touchscreen's /dev/input node as the shell user ("raw touch" setting).
    implementation("dev.rikka.shizuku:api:13.1.5")
    implementation("dev.rikka.shizuku:provider:13.1.5")
    testImplementation("junit:junit:4.13.2")
}
