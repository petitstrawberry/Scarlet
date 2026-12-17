/*
 * A small HTTP server for a Scarlet unikernel: files from the root file
 * system over TCP.
 *
 *   httpd [port] [directory] [log]  defaults: 80, /www, /log
 *
 * GET /path sends the file at <directory>/path, and "/" sends index.html.
 * Each request is appended to the log, which GET /log sends back, so a client
 * sees a file the server wrote. GET /quit stops the server with status 0.
 * One connection is served at a time.
 */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static const char *content_type(const char *path) {
    const char *dot = strrchr(path, '.');
    if (dot && !strcmp(dot, ".html"))
        return "text/html";
    return "text/plain";
}

static void send_all(int fd, const char *data, size_t length) {
    while (length) {
        ssize_t sent = send(fd, data, length, 0);
        if (sent <= 0)
            return;
        data += sent;
        length -= (size_t)sent;
    }
}

static void respond(int fd, int status, const char *reason, const char *type,
                    const char *body, size_t length) {
    char header[160];
    int n = snprintf(header, sizeof(header),
                     "HTTP/1.0 %d %s\r\nContent-Type: %s\r\n"
                     "Content-Length: %zu\r\nConnection: close\r\n\r\n",
                     status, reason, type, length);
    send_all(fd, header, (size_t)n);
    send_all(fd, body, length);
}

static void send_file(int fd, const char *path) {
    struct stat st;
    FILE *file = fopen(path, "r");
    if (!file || fstat(fileno(file), &st) || !S_ISREG(st.st_mode)) {
        if (file)
            fclose(file);
        respond(fd, 404, "Not Found", "text/plain", "not found\n", 10);
        return;
    }
    char *body = malloc((size_t)st.st_size + 1);
    size_t length = body ? fread(body, 1, (size_t)st.st_size, file) : 0;
    fclose(file);
    respond(fd, 200, "OK", content_type(path), body ? body : "", length);
    free(body);
}

int main(int argc, char **argv) {
    int port = argc > 1 ? atoi(argv[1]) : 80;
    const char *root = argc > 2 ? argv[2] : "/www";
    const char *log_path = argc > 3 ? argv[3] : "/log";

    int listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener < 0) {
        perror("socket");
        return 1;
    }
    int one = 1;
    setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_port = htons((unsigned short)port),
        .sin_addr.s_addr = htonl(INADDR_ANY),
    };
    if (bind(listener, (struct sockaddr *)&address, sizeof(address)) ||
        listen(listener, 8)) {
        perror("bind");
        return 1;
    }
    printf("httpd: serving %s on port %d\n", root, port);

    for (unsigned long count = 1;; count++) {
        struct sockaddr_in peer;
        socklen_t peer_size = sizeof(peer);
        int client = accept(listener, (struct sockaddr *)&peer, &peer_size);
        if (client < 0) {
            perror("accept");
            return 1;
        }

        /* The request line is all that is used. */
        char request[1024];
        size_t length = 0;
        while (length < sizeof(request) - 1) {
            ssize_t got = recv(client, request + length,
                               sizeof(request) - 1 - length, 0);
            if (got <= 0)
                break;
            length += (size_t)got;
            request[length] = 0;
            if (strstr(request, "\r\n\r\n"))
                break;
        }
        request[length] = 0;

        char method[8] = "", target[256] = "";
        sscanf(request, "%7s %255s", method, target);

        FILE *log = fopen(log_path, "a");
        if (log) {
            fprintf(log, "%lu %s %s %s\n", count, inet_ntoa(peer.sin_addr),
                    method, target);
            fclose(log);
        }

        int quit = !strcmp(target, "/quit");
        if (strcmp(method, "GET")) {
            respond(client, 405, "Method Not Allowed", "text/plain",
                    "GET only\n", 9);
        } else if (quit) {
            respond(client, 200, "OK", "text/plain", "bye\n", 4);
        } else if (strstr(target, "..")) {
            respond(client, 403, "Forbidden", "text/plain", "forbidden\n", 10);
        } else if (!strcmp(target, "/log")) {
            send_file(client, log_path);
        } else {
            char path[512];
            snprintf(path, sizeof(path), "%s%s", root,
                     strcmp(target, "/") ? target : "/index.html");
            send_file(client, path);
        }
        shutdown(client, SHUT_WR);
        close(client);
        if (quit) {
            printf("httpd: %lu requests\n", count);
            return 0;
        }
    }
}
