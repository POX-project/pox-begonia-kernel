/* Loaded into ninja only: turns `/bin/sh -c CMD` into `sourcefs run -- /bin/sh -c CMD`. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <spawn.h>
#include <stdlib.h>
#include <string.h>

typedef int (*spawn_fn)(pid_t *, const char *, const posix_spawn_file_actions_t *,
                        const posix_spawnattr_t *, char *const[], char *const[]);

int posix_spawn(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa,
                const posix_spawnattr_t *attr, char *const argv[], char *const envp[])
{
    spawn_fn real = (spawn_fn)dlsym(RTLD_NEXT, "posix_spawn");
    char *self = getenv("SOURCEFS_BIN");
    if (self && !strcmp(path, "/bin/sh") && argv[0] && argv[1] && !strcmp(argv[1], "-c") && argv[2]) {
        char *wrapped[] = { self, "run", "--", "/bin/sh", "-c", argv[2], NULL };
        size_t n = 0, k = 0;
        while (envp[n])
            n++;
        char **env = malloc((n + 1) * sizeof(*env));
        if (env) {
            for (size_t i = 0; i < n; i++)
                if (strncmp(envp[i], "LD_PRELOAD=", 11))
                    env[k++] = envp[i];
            env[k] = NULL;
            int rc = real(pid, self, fa, attr, wrapped, env);
            free(env);
            return rc;
        }
    }
    return real(pid, path, fa, attr, argv, envp);
}
