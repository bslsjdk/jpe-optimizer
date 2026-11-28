package dev.jpe.optimizer.runtime;

import java.nio.file.Path;

/**
 * Loads the bundled native runtime once at startup and reports what it found.
 *
 * <p>On a dedicated server this is the only place that proves the jar's own
 * {@code META-INF/natives} payload can be unpacked and linked: world generation
 * itself only reaches the library when the final-density hook is switched on,
 * and that path refuses graphs it cannot lower completely. The check is
 * diagnostic: a missing library logs a warning and leaves the game on Java.
 */
public final class NativeRuntimeSelfCheck {
    private static final System.Logger LOGGER =
            System.getLogger(NativeRuntimeSelfCheck.class.getName());

    private NativeRuntimeSelfCheck() {}

    /**
     * Loads the bundled runtime once at startup and reports what it found.
     *
     * <p>In strict mode ({@code jpe.nativeStrict}, the default) a failure to load
     * aborts startup with the platform and the reason. A tester needs to know
     * immediately that the payload is not working, not discover it an hour later
     * by noticing the game runs at the same speed as before.
     *
     * @return true when the bundled runtime loaded and answered the ABI probe
     * @throws IllegalStateException in strict mode when it did not
     */
    public static boolean logBundledRuntime() {
        Path library = NativeLibraryLoader.resolve();
        if (library == null) {
            String message = "Native runtime: not found (no bundled resource, no override, "
                    + "no local build) on platform " + NativeLibraryLoader.platformDirectory();
            if (NativeLibraryLoader.strict()) {
                throw new IllegalStateException(message);
            }
            LOGGER.log(System.Logger.Level.WARNING, message);
            return false;
        }
        try (NativeRuntime runtime = NativeRuntime.load(library)) {
            LOGGER.log(System.Logger.Level.INFO,
                    "Native runtime ready: path={0} platform={1} perlinStack={2} blender={3} aquiferXoroshiro={4}",
                    library,
                    NativeLibraryLoader.platformDirectory(),
                    runtime.supportsPerlinStack(),
                    runtime.supportsBlenderDensityVolume(),
                    runtime.supportsAquiferXoroshiroOffsets());
            return true;
        } catch (Throwable failure) {
            String message = "Native runtime failed to load from " + library
                    + " (platform " + NativeLibraryLoader.platformDirectory() + "): " + failure;
            if (NativeLibraryLoader.strict()) {
                throw new IllegalStateException(message, failure);
            }
            LOGGER.log(System.Logger.Level.WARNING, message, failure);
            return false;
        }
    }
}
