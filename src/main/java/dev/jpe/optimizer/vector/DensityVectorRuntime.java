package dev.jpe.optimizer.vector;

import dev.jpe.optimizer.JPEOptimizer;
import java.util.Optional;

/** Reflective Vector API activation with bit-exact self-test and runtime scalar fallback. */
public final class DensityVectorRuntime {
    private static final String MODULE = "jdk.incubator.vector";
    private static final String IMPLEMENTATION = "dev.jpe.optimizer.vector.VectorApiDensityKernel";
    private static volatile DensityVectorKernel activeKernel;
    private static volatile String diagnostic = "not initialized";
    private DensityVectorRuntime() {}

    public static synchronized String initialize() {
        if (Boolean.getBoolean("jpe.forceScalar")) {
            activeKernel = null;
            diagnostic = "scalar forced by -Djpe.forceScalar=true";
            return diagnostic;
        }
        Optional<Module> module = ModuleLayer.boot().findModule(MODULE);
        if (module.isEmpty()) {
            activeKernel = null;
            // The message has to say what to do about it. `jdk.incubator.vector` is
            // an incubator module: the JVM does not resolve it unless the launcher
            // passes --add-modules, so on a launcher that does not, this is always
            // the diagnostic and the vector path never runs. Naming the flag turns
            // a silent slow-down into an actionable line.
            diagnostic = "scalar fallback; " + MODULE + " is not resolved "
                    + "(launch the game with --add-modules=" + MODULE + " to enable the "
                    + "vector path)";
            JPEOptimizer.LOGGER.warn("{}", diagnostic);
            return diagnostic;
        }
        try {
            Class<?> type = Class.forName(IMPLEMENTATION, true, DensityVectorRuntime.class.getClassLoader());
            Object instance = type.getField("INSTANCE").get(null);
            if (!(instance instanceof DensityVectorKernel candidate)) {
                activeKernel = null;
                diagnostic = "scalar fallback; incompatible Vector API implementation";
                return diagnostic;
            }
            String failure = verify(candidate);
            if (failure != null) {
                activeKernel = null;
                diagnostic = "scalar fallback; SIMD self-test failed: " + failure;
                JPEOptimizer.LOGGER.warn("{}", diagnostic);
                return diagnostic;
            }
            activeKernel = candidate;
            diagnostic = "active: " + candidate.description() + " (bit-exact self-test passed)";
            return diagnostic;
        } catch (ReflectiveOperationException | LinkageError | RuntimeException exception) {
            activeKernel = null;
            diagnostic = "scalar fallback; Vector API load failed: " + exception.getClass().getSimpleName();
            JPEOptimizer.LOGGER.warn("{}: {}", diagnostic, exception.toString());
            return diagnostic;
        }
    }

    public static boolean enabled() { return activeKernel != null; }
    public static int laneCount() { DensityVectorKernel k = activeKernel; return k == null ? 1 : k.lanes(); }
    public static String diagnostic() { return diagnostic; }

    public static void rangeChoiceConst(float[] values, int length, float minInclusive, float maxExclusive,
                                        float whenInRange, float whenOutOfRange) {
        DensityVectorKernel current = activeKernel;
        if (current == null) {
            ScalarDensityKernel.INSTANCE.rangeChoiceConst(values, length, minInclusive, maxExclusive, whenInRange, whenOutOfRange);
            return;
        }
        try {
            current.rangeChoiceConst(values, length, minInclusive, maxExclusive, whenInRange, whenOutOfRange);
        } catch (RuntimeException | LinkageError exception) {
            disable(exception);
            ScalarDensityKernel.INSTANCE.rangeChoiceConst(values, length, minInclusive, maxExclusive, whenInRange, whenOutOfRange);
        }
    }

    public static void rangeChoice(float[] values, float[] input, float[] whenOutOfRange,
                                   int length, float minInclusive, float maxExclusive) {
        DensityVectorKernel current = activeKernel;
        if (current == null) {
            ScalarDensityKernel.INSTANCE.rangeChoice(values, input, whenOutOfRange,
                    length, minInclusive, maxExclusive);
            return;
        }
        try {
            current.rangeChoice(values, input, whenOutOfRange, length, minInclusive, maxExclusive);
        } catch (RuntimeException | LinkageError exception) {
            disable(exception);
            ScalarDensityKernel.INSTANCE.rangeChoice(values, input, whenOutOfRange,
                    length, minInclusive, maxExclusive);
        }
    }

    public static void minMax(float[] left, float[] right, int length, boolean minimum) {
        DensityVectorKernel current = activeKernel;
        if (current == null) {
            ScalarDensityKernel.INSTANCE.minMax(left, right, length, minimum);
            return;
        }
        try {
            current.minMax(left, right, length, minimum);
        } catch (RuntimeException | LinkageError exception) {
            disable(exception);
            ScalarDensityKernel.INSTANCE.minMax(left, right, length, minimum);
        }
    }

    public static void minMaxConst(float[] values, int length, float operand, boolean minimum) {
        DensityVectorKernel current = activeKernel;
        if (current == null) {
            ScalarDensityKernel.INSTANCE.minMaxConst(values, length, operand, minimum);
            return;
        }
        try {
            current.minMaxConst(values, length, operand, minimum);
        } catch (RuntimeException | LinkageError exception) {
            disable(exception);
            ScalarDensityKernel.INSTANCE.minMaxConst(values, length, operand, minimum);
        }
    }

    public static void binary(float[] left, float[] right, int length, DensityVectorKernel.BinaryOp operation) {
        DensityVectorKernel current = activeKernel;
        if (current == null) {
            ScalarDensityKernel.INSTANCE.binary(left, right, length, operation);
            return;
        }
        try {
            current.binary(left, right, length, operation);
        } catch (RuntimeException | LinkageError exception) {
            disable(exception);
            ScalarDensityKernel.INSTANCE.binary(left, right, length, operation);
        }
    }

    public static void binaryConst(float[] values, int length, float operand, DensityVectorKernel.BinaryOp operation) {
        DensityVectorKernel current = activeKernel;
        if (current == null) {
            ScalarDensityKernel.INSTANCE.binaryConst(values, length, operand, operation);
            return;
        }
        try {
            current.binaryConst(values, length, operand, operation);
        } catch (RuntimeException | LinkageError exception) {
            disable(exception);
            ScalarDensityKernel.INSTANCE.binaryConst(values, length, operand, operation);
        }
    }

    public static void binaryConstLeft(float[] values, int length, float operand, DensityVectorKernel.BinaryOp operation) {
        DensityVectorKernel current = activeKernel;
        if (current == null) {
            ScalarDensityKernel.INSTANCE.binaryConstLeft(values, length, operand, operation);
            return;
        }
        try {
            current.binaryConstLeft(values, length, operand, operation);
        } catch (RuntimeException | LinkageError exception) {
            disable(exception);
            ScalarDensityKernel.INSTANCE.binaryConstLeft(values, length, operand, operation);
        }
    }

    public static void perlinLerpAdd(float[] values, int offset, float[] relativeY, int length, float ax, float az, float amplitude, float[] cornerXZ, float[] cornerY) {
        DensityVectorKernel k = activeKernel;
        if (k == null) { ScalarDensityKernel.INSTANCE.perlinLerpAdd(values, offset, relativeY, length, ax, az, amplitude, cornerXZ, cornerY); return; }
        try { k.perlinLerpAdd(values, offset, relativeY, length, ax, az, amplitude, cornerXZ, cornerY); }
        catch (RuntimeException | LinkageError e) { disable(e); ScalarDensityKernel.INSTANCE.perlinLerpAdd(values, offset, relativeY, length, ax, az, amplitude, cornerXZ, cornerY); }
    }

    private static synchronized void disable(Throwable failure) {
        if (activeKernel != null) {
            activeKernel = null;
            diagnostic = "scalar fallback after SIMD runtime failure: " + failure.getClass().getSimpleName();
            JPEOptimizer.LOGGER.warn("{}: {}", diagnostic, failure.toString());
        }
    }

    private static String verify(DensityVectorKernel candidate) {
        int[] lengths = {0, 1, 3, 4, 5, 15, 16, 17, 65, 257};
        float[] edges = {0.0F, -0.0F, 1.0F, -1.0F, 0.2F, 0.8F,
                Float.POSITIVE_INFINITY, Float.NEGATIVE_INFINITY,
                Float.intBitsToFloat(0x7fc01234), Float.intBitsToFloat(0xffc05678),
                Float.MAX_VALUE, -Float.MAX_VALUE};
        float canary = 123456.75F;
        for (int length : lengths) {
            float[] source = new float[length + 5], right = new float[length + 5];
            for (int i = 0; i < source.length; ++i) {
                source[i] = i < length ? edges[i % edges.length] : canary + i;
                right[i] = i < length ? edges[(i * 5 + 3) % edges.length] : -canary - i;
            }
            float in = Float.intBitsToFloat(0x7fc02345), out = Float.intBitsToFloat(0xffc06789);
            float[] expected = source.clone(), actual = source.clone();
            ScalarDensityKernel.INSTANCE.rangeChoiceConst(expected, length, 0.2F, 0.8F, in, out);
            candidate.rangeChoiceConst(actual, length, 0.2F, 0.8F, in, out);
            String mismatch = compare("rangeChoiceConst", length, expected, actual);
            if (mismatch != null) return mismatch;

            float[] rangeInput = right.clone();
            float[] outOfRange = right.clone();
            for (int i = 0; i < outOfRange.length; ++i) {
                outOfRange[i] = edges[(i * 7 + 5) % edges.length];
            }
            expected = source.clone();
            actual = source.clone();
            ScalarDensityKernel.INSTANCE.rangeChoice(expected, rangeInput, outOfRange,
                    length, 0.2F, 0.8F);
            candidate.rangeChoice(actual, rangeInput, outOfRange,
                    length, 0.2F, 0.8F);
            mismatch = compare("rangeChoice", length, expected, actual);
            if (mismatch != null) return mismatch;

            for (BinaryDensityOperation operation : BinaryDensityOperation.values()) {
                expected = source.clone(); actual = source.clone();
                ScalarDensityKernel.INSTANCE.binary(expected, right, length, operation.operation);
                candidate.binary(actual, right, length, operation.operation);
                mismatch = compare("binary-" + operation, length, expected, actual);
                if (mismatch != null) return mismatch;

                for (float operand : edges) {
                    expected = source.clone(); actual = source.clone();
                    ScalarDensityKernel.INSTANCE.binaryConst(expected, length, operand, operation.operation);
                    candidate.binaryConst(actual, length, operand, operation.operation);
                    mismatch = compare("binary-constant-" + operation, length, expected, actual);
                    if (mismatch != null) return mismatch;

                    expected = source.clone(); actual = source.clone();
                    ScalarDensityKernel.INSTANCE.binaryConstLeft(expected, length, operand, operation.operation);
                    candidate.binaryConstLeft(actual, length, operand, operation.operation);
                    mismatch = compare("binary-constant-left-" + operation, length, expected, actual);
                    if (mismatch != null) return mismatch;
                }
            }

            float[] ry = new float[length + 3], expectedP = new float[length + 7], actualP = new float[length + 7];
            float[] cx = {0.125F,-0.75F,1.25F,-1.5F,0.875F,-0.25F,1.75F,-1.125F};
            float[] cy = {-0.5F,0.25F,0.75F,-1.0F,0.375F,1.125F,-0.625F,0.875F};
            for (int i = 0; i < ry.length; ++i) ry[i] = (i % 17) / 16.0F;
            for (int i = 0; i < expectedP.length; ++i) expectedP[i] = actualP[i] = canary + i * 0.125F;
            ScalarDensityKernel.INSTANCE.perlinLerpAdd(expectedP, 2, ry, length, 0.37F, 0.61F, 0.85F, cx, cy);
            candidate.perlinLerpAdd(actualP, 2, ry, length, 0.37F, 0.61F, 0.85F, cx, cy);
            mismatch = compare("perlin-lerp-add", length, expectedP, actualP);
            if (mismatch != null) return mismatch;

            for (boolean minimum : new boolean[]{true, false}) {
                expected = source.clone(); actual = source.clone();
                ScalarDensityKernel.INSTANCE.minMax(expected, right, length, minimum);
                candidate.minMax(actual, right, length, minimum);
                mismatch = compare(minimum ? "min" : "max", length, expected, actual);
                if (mismatch != null) return mismatch;

                for (float operand : edges) {
                    expected = source.clone(); actual = source.clone();
                    ScalarDensityKernel.INSTANCE.minMaxConst(expected, length, operand, minimum);
                    candidate.minMaxConst(actual, length, operand, minimum);
                    mismatch = compare(minimum ? "min-constant" : "max-constant", length, expected, actual);
                    if (mismatch != null) return mismatch;
                }
            }
        }
        return null;
    }

    private enum BinaryDensityOperation {
        ADD(DensityVectorKernel.BinaryOp.ADD),
        SUBTRACT(DensityVectorKernel.BinaryOp.SUBTRACT),
        MULTIPLY(DensityVectorKernel.BinaryOp.MULTIPLY),
        DIVIDE(DensityVectorKernel.BinaryOp.DIVIDE);

        private final DensityVectorKernel.BinaryOp operation;
        BinaryDensityOperation(DensityVectorKernel.BinaryOp operation) { this.operation = operation; }
    }

    private static String compare(String operation, int length, float[] expected, float[] actual) {
        for (int i = 0; i < expected.length; ++i) {
            if (Float.floatToRawIntBits(expected[i]) != Float.floatToRawIntBits(actual[i])) {
                return operation + " mismatch at index " + i + " for length " + length
                        + ": expected=0x" + Integer.toHexString(Float.floatToRawIntBits(expected[i]))
                        + ", actual=0x" + Integer.toHexString(Float.floatToRawIntBits(actual[i]));
            }
        }
        return null;
    }
}
