set -e
cd /tmp
# pthread_cancel of a thread waiting on a condition variable: glibc's
# SIGCANCEL, sent by tgkill, cancels it only if its siginfo says SI_TKILL
# from this process; join then gives PTHREAD_CANCELED (VLC's quit).
cat > c.c << 'EOF'
#include <pthread.h>
#include <stdio.h>
#include <unistd.h>
static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t c = PTHREAD_COND_INITIALIZER;
static void *waiter(void *arg) {
    pthread_mutex_lock(&m);
    pthread_cleanup_push((void (*)(void *))pthread_mutex_unlock, &m);
    for (;;)
        pthread_cond_wait(&c, &m);
    pthread_cleanup_pop(1);
    return arg;
}
int main(void) {
    pthread_t t;
    void *result;
    pthread_create(&t, NULL, waiter, NULL);
    usleep(100000);
    pthread_cancel(t);
    pthread_join(t, &result);
    printf("canceled %d\n", result == PTHREAD_CANCELED);
    return 0;
}
EOF
gcc -O2 -pthread -o c c.c
./c
