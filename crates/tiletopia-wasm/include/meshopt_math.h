// meshopt's math.h for wasm32 leaves these out, and rust's compiler_builtins has them
#ifdef __cplusplus
extern "C" {
#endif
float ceilf(float);
float cosf(float);
float floorf(float);
float frexpf(float, int *);
float ldexpf(float, int);
float log2f(float);
#ifdef __cplusplus
}
#endif
