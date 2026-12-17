/*
 * Checks of threads, for an image that has them: calling pthread_create is what
 * makes `cargo scarlet` select the kernel's scheduler. Returns the number of
 * failed checks.
 */
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define THREADS 4
#define ROUNDS 2000

static int failures;

static void check(const char *name, int ok) {
    failures += !ok;
    printf("%s %s\n", ok ? "ok  " : "FAIL", name);
}

static _Thread_local int local = 7;
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t condition = PTHREAD_COND_INITIALIZER;
static pthread_key_t key;
static int counter, arrived, destroyed, local_ok;

static void pause_ms(long ms) {
    struct timespec time = {0, ms * 1000000};
    nanosleep(&time, 0);
}

static void *echo(void *argument) { return argument; }

static void *count(void *argument) {
    long number = (long)argument;
    int ok = local == 7;
    local = 100 + (int)number;
    errno = (int)number;
    for (int i = 0; i < ROUNDS; i++) {
        pthread_mutex_lock(&mutex);
        int value = counter;
        if (i % 500 == 0) {
            pause_ms(1);
        }
        counter = value + 1;
        pthread_mutex_unlock(&mutex);
    }
    ok &= local == 100 + (int)number && errno == (int)number;
    pthread_mutex_lock(&mutex);
    local_ok += ok;
    pthread_mutex_unlock(&mutex);
    return 0;
}

static void *arrive(void *argument) {
    (void)argument;
    pthread_mutex_lock(&mutex);
    arrived++;
    pthread_cond_signal(&condition);
    pthread_mutex_unlock(&mutex);
    return 0;
}

static void destroy(void *value) { destroyed += value == &key; }

static void *use_key(void *argument) {
    (void)argument;
    pthread_setspecific(key, &key);
    pthread_exit((void *)5);
}

static volatile int spinning, stop;
static volatile unsigned long registers_ok = 1;

/* Never enters the kernel, so only a timer interrupt can switch away from it.
 * The live values show whether the switch keeps the registers. */
static void *spin(void *argument) {
    unsigned long seed = (unsigned long)argument, a = seed, b = seed * 3, c = seed * 5, d = seed * 7;
    spinning = 1;
    while (!stop) {
        a += 1, b += 3, c += 5, d += 7;
        if (b != a * 3 || c != a * 5 || d != a * 7) {
            registers_ok = 0;
        }
    }
    return 0;
}

static sem_t released;

static void *release(void *argument) {
    (void)argument;
    char large[32768];
    memset(large, 1, sizeof(large));
    __asm__ volatile("" : : "r"(large) : "memory");
    sem_post(&released);
    return 0;
}

static void *allocate(void *argument) {
    long ok = 1;
    for (int i = 1; i < 300; i++) {
        unsigned char *p = malloc(i * 97);
        if (!p) {
            return 0;
        }
        memset(p, (int)(long)argument, i * 97);
        if (i % 50 == 0) {
            sched_yield();
        }
        ok &= p[0] == (long)argument && p[i * 97 - 1] == (long)argument;
        free(p);
    }
    return (void *)ok;
}

int check_threads(void) {
    pthread_t threads[THREADS], one;
    void *result = 0;

    int error = pthread_create(&one, 0, echo, &key);
    check("pthread_create", error == 0);
    if (error) {
        printf("     pthread_create: %s\n", strerror(error));
        return failures;
    }
    check("pthread_join returns the result", pthread_join(one, &result) == 0 && result == &key);

    for (long i = 0; i < THREADS; i++) {
        failures += pthread_create(&threads[i], 0, count, (void *)i) != 0;
    }
    for (int i = 0; i < THREADS; i++) {
        pthread_join(threads[i], 0);
    }
    check("a mutex excludes other threads", counter == THREADS * ROUNDS);
    check("each thread has its own thread-local data", local_ok == THREADS && local == 7);

    for (int i = 0; i < THREADS; i++) {
        failures += pthread_create(&threads[i], 0, arrive, 0) != 0;
    }
    pthread_mutex_lock(&mutex);
    while (arrived < THREADS) {
        pthread_cond_wait(&condition, &mutex);
    }
    pthread_mutex_unlock(&mutex);
    for (int i = 0; i < THREADS; i++) {
        pthread_join(threads[i], 0);
    }
    check("a condition variable wakes a thread", arrived == THREADS);

    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_nsec += 10000000;
    if (deadline.tv_nsec >= 1000000000) {
        deadline.tv_nsec -= 1000000000;
        deadline.tv_sec++;
    }
    pthread_mutex_lock(&mutex);
    error = pthread_cond_timedwait(&condition, &mutex, &deadline);
    pthread_mutex_unlock(&mutex);
    check("a timed wait ends", error == ETIMEDOUT);

    pthread_key_create(&key, destroy);
    pthread_create(&one, 0, use_key, 0);
    pthread_join(one, &result);
    check("pthread_exit and key destructors", result == (void *)5 && destroyed == 1);

    pthread_create(&threads[0], 0, spin, (void *)11);
    pthread_create(&threads[1], 0, spin, (void *)13);
    while (!spinning) {
    }
    pause_ms(50);
    stop = 1;
    pthread_join(threads[0], 0);
    pthread_join(threads[1], 0);
    check("a busy thread is interrupted", registers_ok);

    /* Enough of them that leaking stacks or tasks would show. */
    pthread_attr_t attributes;
    pthread_attr_init(&attributes);
    pthread_attr_setdetachstate(&attributes, PTHREAD_CREATE_DETACHED);
    pthread_attr_setstacksize(&attributes, 2048);
    sem_init(&released, 0, 0);
    int started = 0;
    for (int i = 0; i < 2000; i++) {
        if (pthread_create(&one, &attributes, release, 0)) {
            break;
        }
        started++;
        while (sem_wait(&released)) {
        }
    }
    check("2000 detached threads", started == 2000);

    int ok = 1;
    for (long i = 0; i < THREADS; i++) {
        pthread_create(&threads[i], 0, allocate, (void *)(i + 1));
    }
    for (int i = 0; i < THREADS; i++) {
        pthread_join(threads[i], &result);
        ok &= result == (void *)1;
    }
    check("malloc in several threads", ok);
    return failures;
}
