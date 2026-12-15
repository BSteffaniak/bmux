plugins {
    id("com.android.application") version "9.1.0"
    id("org.jetbrains.kotlin.plugin.compose") version "2.2.0"
}

android {
    namespace = "io.bmux.android"
    // These three match the SDK `nix develop .#android` provides (flake.nix); that SDK is
    // read-only, so Gradle cannot download a version it lacks. Change both together.
    compileSdk = 36
    buildToolsVersion = "36.0.0"
    ndkVersion = "29.0.14206865"

    defaultConfig {
        applicationId = "io.bmux.android"
        minSdk = 29
        targetSdk = 36
        // Release builds are stamped by `scripts/android.sh release-apk` (CI passes the
        // release's version); the code must grow with every build a phone updates to.
        versionCode = (findProperty("bmux.android.versionCode") as String?)?.toInt() ?: 1
        versionName = (findProperty("bmux.android.versionName") as String?) ?: "0.1.0-dev"
        manifestPlaceholders["appLabel"] = "bmux"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    // Release signing comes from Gradle properties or the environment, never the
    // repository: bmux.android.keystore / BMUX_ANDROID_KEYSTORE (a keystore file),
    // bmux.android.keystorePassword / BMUX_ANDROID_KEYSTORE_PASSWORD,
    // bmux.android.keyAlias / BMUX_ANDROID_KEY_ALIAS and bmux.android.keyPassword /
    // BMUX_ANDROID_KEY_PASSWORD (defaults to the keystore's). `scripts/android.sh
    // keystore` makes a local one. Without them a release build is left unsigned.
    fun signingSetting(property: String, env: String): String? =
        (findProperty(property) as String?)?.takeIf { it.isNotBlank() }
            ?: System.getenv(env)?.takeIf { it.isNotBlank() }
    val releaseKeystore = signingSetting("bmux.android.keystore", "BMUX_ANDROID_KEYSTORE")
    val releaseSigning = releaseKeystore?.let { path ->
        val storePassword = signingSetting("bmux.android.keystorePassword", "BMUX_ANDROID_KEYSTORE_PASSWORD")
            ?: throw GradleException("bmux.android.keystore is set but its password is not")
        signingConfigs.create("release") {
            storeFile = file(path)
            this.storePassword = storePassword
            keyAlias = signingSetting("bmux.android.keyAlias", "BMUX_ANDROID_KEY_ALIAS") ?: "bmux"
            keyPassword = signingSetting("bmux.android.keyPassword", "BMUX_ANDROID_KEY_PASSWORD") ?: storePassword
        }
    }

    buildTypes {
        // Debug builds are signed with each machine's own debug key, so they get their own
        // id and name: they install beside the signed release app instead of clashing.
        debug {
            applicationIdSuffix = ".debug"
            manifestPlaceholders["appLabel"] = "bmux debug"
            buildConfigField("boolean", "ALPHA_TELEMETRY_ENABLED", "true")
        }

        create("alpha") {
            initWith(getByName("debug"))
            applicationIdSuffix = ".alpha"
            versionNameSuffix = "-internal"
            manifestPlaceholders["appLabel"] = "bmux alpha"
            matchingFallbacks += listOf("debug")
            buildConfigField("boolean", "ALPHA_TELEMETRY_ENABLED", "true")
        }

        release {
            isMinifyEnabled = false
            releaseSigning?.let { signingConfig = it }
            buildConfigField("boolean", "ALPHA_TELEMETRY_ENABLED", "false")
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_21
        targetCompatibility = JavaVersion.VERSION_21
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    sourceSets {
        getByName("main").jniLibs.srcDirs(file("../generated/jniLibs"))
    }

}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.03.01"))

    implementation("androidx.activity:activity-compose:1.11.0")
    implementation("androidx.core:core-ktx:1.17.0")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.9.4")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.9.4")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.9.4")
    implementation("androidx.security:security-crypto:1.1.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")

    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.compose.material3:material3")
    implementation("com.google.android.material:material:1.13.0")
    debugImplementation("androidx.compose.ui:ui-tooling")

    implementation("net.java.dev.jna:jna:5.17.0@aar")

    // Scan QR: CameraX for frames, ZXing's pure-Java reader to decode them (no native code,
    // no Google Play services; it also reads the inverted codes dark terminals draw).
    implementation("androidx.camera:camera-camera2:1.4.2")
    implementation("androidx.camera:camera-lifecycle:1.4.2")
    implementation("androidx.camera:camera-view:1.4.2")
    implementation("com.google.zxing:core:3.5.3")

    androidTestImplementation("androidx.test:core-ktx:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test:rules:1.7.0")
}
