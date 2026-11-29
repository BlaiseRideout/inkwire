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

    buildTypes {
        release {
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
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
}

kotlin {
    jvmToolchain(17)
}

// Unit tests only (JVM); nothing ships in the APK.
dependencies {
    testImplementation("junit:junit:4.13.2")
}
