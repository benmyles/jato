// Linked only into a managed Cargo build script. The process has exactly
// Cargo's descriptors and environment. A normal program, test, or compiler
// never loads a preload library just to intercept a build script.
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

__attribute__((constructor))
static void jato_build_script(int argc, char **argv, char **envp) {
    const char *jato = getenv("RUSTC_WRAPPER");
    const char *target = getenv("CARGO_TARGET_DIR");
    const char *managed = getenv("JATO_MANAGED");
    if (argc != 1 || !managed || strcmp(managed, "1") || !getenv("JATO_SESSION") ||
        !getenv("OUT_DIR") || !getenv("HOST") || !getenv("TARGET") ||
        getenv("JATO_SCRIPT_DIRECT") || !jato || *jato != '/' || !target || *target != '/')
        return;
    size_t n = strlen(target);
    if (strncmp(argv[0], target, n) || argv[0][n] != '/' || !strstr(argv[0] + n, "/build/"))
        return;
    const char *name = strrchr(argv[0], '/') + 1;
    if (strncmp(name, "build-script-", 13) && strncmp(name, "build_script_", 13))
        return;
    char *args[] = {(char *)jato, "__script", argv[0], NULL};
    execve(jato, args, envp);
}
