package dev.jpe.optimizer.runtime;

import static org.junit.jupiter.api.Assertions.assertDoesNotThrow;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

/**
 * Strict mode is the difference between a tester seeing the reason a payload did
 * not load and a tester playing a game that silently does nothing.
 */
class NativeStrictModeTest {

    @AfterEach
    void clear() {
        System.clearProperty(NativeLibraryLoader.STRICT_PROPERTY);
        System.clearProperty(NativeLibraryLoader.PLATFORM_PROPERTY);
        NativeLibraryLoader.resetForTests();
    }

    @Test
    void strictIsTheDefault() {
        // A tester gets no arguments and no documentation: the safe-for-diagnosis
        // behaviour has to be what happens when nothing is configured.
        System.clearProperty(NativeLibraryLoader.STRICT_PROPERTY);
        assertTrue(NativeLibraryLoader.strict());
    }

    @Test
    void explicitFalseRestoresGracefulDegradation() {
        System.setProperty(NativeLibraryLoader.STRICT_PROPERTY, "false");
        assertTrue(!NativeLibraryLoader.strict());
    }

    @Test
    void missingPayloadThrowsWithThePlatformInTheMessage() {
        // Pick a platform no build produces, so the lookup is guaranteed to fail
        // regardless of what this machine happens to have on disk.
        System.setProperty(NativeLibraryLoader.PLATFORM_PROPERTY, "plan9-pdp11");
        System.setProperty(NativeLibraryLoader.STRICT_PROPERTY, "true");
        NativeLibraryLoader.resetForTests();

        IllegalStateException failure = assertThrows(IllegalStateException.class,
                () -> NativeLibraryLoader.resolve(NativeLibraryLoader.RUNTIME_LIBRARY));
        assertTrue(failure.getMessage().contains("plan9-pdp11"),
                "the message must name the platform, got: " + failure.getMessage());
        assertTrue(failure.getMessage().contains("jpe.nativeStrict"),
                "the message must name the property that relaxes it, got: " + failure.getMessage());
    }

    @Test
    void missingPayloadReturnsNullWhenNotStrict() {
        System.setProperty(NativeLibraryLoader.PLATFORM_PROPERTY, "plan9-pdp11");
        System.setProperty(NativeLibraryLoader.STRICT_PROPERTY, "false");
        NativeLibraryLoader.resetForTests();

        assertDoesNotThrow(() -> {
            if (NativeLibraryLoader.resolve(NativeLibraryLoader.RUNTIME_LIBRARY) != null) {
                throw new AssertionError("a platform no build targets must not resolve");
            }
        });
    }
}
