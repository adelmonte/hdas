#include <linux/bpf.h>
#include <bpf/bpf_helpers.h>

char LICENSE[] SEC("license") = "GPL";

#define MAX_PATTERNS 16
#define PATTERN_LEN 64

// Set in event.flags for mkdir and rename targets, which always create the
// path. Bit 31 is unused by open flags.
#define EVENT_CREATED (1u << 31)
#define AT_FDCWD -100

struct event {
    __u32 pid;
    __s32 dfd;
    __u32 flags;
    char comm[16];
    char filename[256];
};

struct pattern {
    char prefix[PATTERN_LEN];
};

// Path prefixes to match, populated from the config by userspace before
// the programs are attached. Zeroed entries are unused.
struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, MAX_PATTERNS);
    __type(key, __u32);
    __type(value, struct pattern);
} patterns SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_PERF_EVENT_ARRAY);
    __uint(key_size, sizeof(__u32));
    __uint(value_size, sizeof(__u32));
} events SEC(".maps");

// mkdir and rename events wait here, keyed by thread, until the syscall
// returns: only a successful one created anything (mkdir -p on an existing
// directory fails with EEXIST).
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 4096);
    __type(key, __u64);
    __type(value, struct event);
} pending SEC(".maps");

struct sys_exit_args {
    unsigned long long common;
    long syscall_nr;
    long ret;
};

// Argument layout of sys_enter_openat and sys_enter_openat2: 8 bytes of
// common tracepoint fields, the syscall number, then the syscall arguments
// at 8-byte offsets. The third is the flags for openat and a pointer to
// struct open_how (whose first field is the flags) for openat2.
struct openat_args {
    unsigned long long common;
    long syscall_nr;
    long dfd;
    const char *filename;
    unsigned long flags;
};

struct openat2_args {
    unsigned long long common;
    long syscall_nr;
    long dfd;
    const char *filename;
    const __u64 *how;
};

struct mkdir_args {
    unsigned long long common;
    long syscall_nr;
    const char *pathname;
};

struct mkdirat_args {
    unsigned long long common;
    long syscall_nr;
    long dfd;
    const char *pathname;
};

struct rename_args {
    unsigned long long common;
    long syscall_nr;
    const char *oldname;
    const char *newname;
};

// Shared by renameat and renameat2
struct renameat_args {
    unsigned long long common;
    long syscall_nr;
    long olddfd;
    const char *oldname;
    long newdfd;
    const char *newname;
};

static __always_inline int matches_pattern(const char *p) {
    for (__u32 i = 0; i < MAX_PATTERNS; i++) {
        __u32 key = i;
        struct pattern *pat = bpf_map_lookup_elem(&patterns, &key);
        if (!pat || pat->prefix[0] == '\0')
            continue;
        int ok = 1;
        for (int j = 0; j < PATTERN_LEN; j++) {
            char c = pat->prefix[j];
            if (c == '\0')
                break;
            if (p[j] != c) {
                ok = 0;
                break;
            }
        }
        if (ok)
            return 1;
    }
    return 0;
}

static __always_inline int is_hdas(const char *p) {
    for (int i = 0; i < 200; i++) {
        if (p[i] == '\0') return 0;
        if (p[i] == '/' && p[i+1] == 'h' && p[i+2] == 'd' && p[i+3] == 'a' && p[i+4] == 's'
            && (p[i+5] == '/' || p[i+5] == '\0')) return 1;
    }
    return 0;
}

// Fill an event for a path and report whether it passes the filters
static __always_inline int fill_event(struct event *e, long dfd, const char *uptr, __u32 flags) {
    e->pid = bpf_get_current_pid_tgid() >> 32;
    e->dfd = (__s32)dfd;
    e->flags = flags;
    bpf_get_current_comm(&e->comm, sizeof(e->comm));
    if (bpf_probe_read_user_str(&e->filename, sizeof(e->filename), uptr) <= 0)
        return 0;
    return matches_pattern(e->filename) && !is_hdas(e->filename);
}

static __always_inline int handle_open(void *ctx, long dfd, const char *uptr, __u64 flags) {
    struct event e = {};
    if (fill_event(&e, dfd, uptr, (__u32)flags))
        bpf_perf_event_output(ctx, &events, BPF_F_CURRENT_CPU, &e, sizeof(e));
    return 0;
}

static __always_inline int handle_create(long dfd, const char *uptr) {
    struct event e = {};
    if (fill_event(&e, dfd, uptr, EVENT_CREATED)) {
        __u64 tid = bpf_get_current_pid_tgid();
        bpf_map_update_elem(&pending, &tid, &e, BPF_ANY);
    }
    return 0;
}

static __always_inline int handle_create_exit(struct sys_exit_args *ctx) {
    __u64 tid = bpf_get_current_pid_tgid();
    struct event *e = bpf_map_lookup_elem(&pending, &tid);
    if (!e)
        return 0;
    if (ctx->ret == 0)
        bpf_perf_event_output(ctx, &events, BPF_F_CURRENT_CPU, e, sizeof(*e));
    bpf_map_delete_elem(&pending, &tid);
    return 0;
}

SEC("tracepoint/syscalls/sys_enter_openat")
int trace_openat(struct openat_args *ctx) {
    return handle_open(ctx, ctx->dfd, ctx->filename, ctx->flags);
}

SEC("tracepoint/syscalls/sys_enter_openat2")
int trace_openat2(struct openat2_args *ctx) {
    __u64 flags = 0;
    bpf_probe_read_user(&flags, sizeof(flags), ctx->how);
    return handle_open(ctx, ctx->dfd, ctx->filename, flags);
}

// Directories made with mkdir and files saved by writing a temporary and
// renaming it over the real name are created without an open of their own
// name, so the target of each successful call counts as created.
SEC("tracepoint/syscalls/sys_enter_mkdir")
int trace_mkdir(struct mkdir_args *ctx) {
    return handle_create(AT_FDCWD, ctx->pathname);
}

SEC("tracepoint/syscalls/sys_enter_mkdirat")
int trace_mkdirat(struct mkdirat_args *ctx) {
    return handle_create(ctx->dfd, ctx->pathname);
}

SEC("tracepoint/syscalls/sys_enter_rename")
int trace_rename(struct rename_args *ctx) {
    return handle_create(AT_FDCWD, ctx->newname);
}

SEC("tracepoint/syscalls/sys_enter_renameat")
int trace_renameat(struct renameat_args *ctx) {
    return handle_create(ctx->newdfd, ctx->newname);
}

SEC("tracepoint/syscalls/sys_enter_renameat2")
int trace_renameat2(struct renameat_args *ctx) {
    return handle_create(ctx->newdfd, ctx->newname);
}

SEC("tracepoint/syscalls/sys_exit_mkdir")
int trace_mkdir_exit(struct sys_exit_args *ctx) {
    return handle_create_exit(ctx);
}

SEC("tracepoint/syscalls/sys_exit_mkdirat")
int trace_mkdirat_exit(struct sys_exit_args *ctx) {
    return handle_create_exit(ctx);
}

SEC("tracepoint/syscalls/sys_exit_rename")
int trace_rename_exit(struct sys_exit_args *ctx) {
    return handle_create_exit(ctx);
}

SEC("tracepoint/syscalls/sys_exit_renameat")
int trace_renameat_exit(struct sys_exit_args *ctx) {
    return handle_create_exit(ctx);
}

SEC("tracepoint/syscalls/sys_exit_renameat2")
int trace_renameat2_exit(struct sys_exit_args *ctx) {
    return handle_create_exit(ctx);
}
