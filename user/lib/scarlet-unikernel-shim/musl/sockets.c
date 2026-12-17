/*
 * Checks of sockets, for an image that has them: creating a socket is what
 * makes `cargo scarlet` select the kernel's network component. They use the
 * loopback address and local sockets, so the image needs no network device.
 * Returns the number of failed checks.
 */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static int failures;

static void check(const char *name, int ok) {
    failures += !ok;
    printf("%s %s\n", ok ? "ok  " : "FAIL", name);
}

static struct sockaddr_in loopback(int port) {
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_port = htons((unsigned short)port),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    return address;
}

static void check_tcp(void) {
    struct sockaddr_in address = loopback(7000);
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    check("TCP socket", listener >= 0);
    check("bind", bind(listener, (struct sockaddr *)&address, sizeof(address)) == 0);
    check("listen", listen(listener, 4) == 0);

    /* One thread plays both ends, so nothing here may wait for the peer. */
    int client = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    int connected = connect(client, (struct sockaddr *)&address, sizeof(address));
    check("connect", connected == 0 || errno == EINPROGRESS);

    struct pollfd wait = {.fd = listener, .events = POLLIN};
    check("poll sees the connection", poll(&wait, 1, 1000) == 1 && (wait.revents & POLLIN));
    struct sockaddr_in peer;
    socklen_t peer_size = sizeof(peer);
    int server = accept(listener, (struct sockaddr *)&peer, &peer_size);
    check("accept", server >= 0 && peer.sin_addr.s_addr == htonl(INADDR_LOOPBACK));

    wait = (struct pollfd){.fd = client, .events = POLLOUT};
    check("the client is connected", poll(&wait, 1, 1000) == 1 && (wait.revents & POLLOUT));
    check("send", send(client, "ping", 4, 0) == 4);
    char buffer[16] = "";
    wait = (struct pollfd){.fd = server, .events = POLLIN};
    check("poll sees data", poll(&wait, 1, 1000) == 1);
    check("recv", recv(server, buffer, sizeof(buffer), 0) == 4 && !memcmp(buffer, "ping", 4));
    check("reply", send(server, "pong!", 5, 0) == 5);
    wait = (struct pollfd){.fd = client, .events = POLLIN};
    poll(&wait, 1, 1000);
    check("recv reply", recv(client, buffer, sizeof(buffer), 0) == 5 && !memcmp(buffer, "pong!", 5));

    struct sockaddr_in name;
    socklen_t name_size = sizeof(name);
    check("getsockname", getsockname(server, (struct sockaddr *)&name, &name_size) == 0 &&
                             name.sin_port == htons(7000));
    close(client);
    close(server);
    close(listener);
}

static void check_udp(void) {
    struct sockaddr_in address = loopback(7001);
    int receiver = socket(AF_INET, SOCK_DGRAM, 0);
    int sender = socket(AF_INET, SOCK_DGRAM, 0);
    check("UDP sockets", receiver >= 0 && sender >= 0);
    check("UDP bind", bind(receiver, (struct sockaddr *)&address, sizeof(address)) == 0);
    check("sendto", sendto(sender, "datagram", 8, 0, (struct sockaddr *)&address,
                           sizeof(address)) == 8);
    char buffer[16] = "";
    struct sockaddr_in from;
    socklen_t from_size = sizeof(from);
    struct pollfd wait = {.fd = receiver, .events = POLLIN};
    check("poll sees the datagram", poll(&wait, 1, 1000) == 1);
    check("recvfrom", recvfrom(receiver, buffer, sizeof(buffer), 0, (struct sockaddr *)&from,
                               &from_size) == 8 &&
                          !memcmp(buffer, "datagram", 8));
    close(sender);
    close(receiver);
}

static void check_local(void) {
    int pair[2];
    check("socketpair", socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
    char buffer[8] = "";
    check("local send", write(pair[0], "local", 5) == 5);
    check("local recv", read(pair[1], buffer, sizeof(buffer)) == 5 && !memcmp(buffer, "local", 5));
    close(pair[0]);
    check("local end of stream", read(pair[1], buffer, sizeof(buffer)) == 0);
    close(pair[1]);
}

int check_sockets(void) {
    check_tcp();
    check_udp();
    check_local();
    return failures;
}
