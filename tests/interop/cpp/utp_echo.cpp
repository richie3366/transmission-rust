// Echoes everything it receives over one uTP connection, using libutp.
//
//   utp_echo listen          prints its port, then waits for a connection
//   utp_echo connect PORT    opens a connection and sends "hello"

#include <arpa/inet.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>

#include <libutp/utp.h>

namespace
{
int fd = -1;
utp_socket* connection = nullptr;
std::string pending;
bool done = false;

void flush()
{
    while (connection != nullptr && !pending.empty())
    {
        auto const sent = utp_write(connection, pending.data(), pending.size());
        if (sent <= 0)
        {
            return;
        }
        pending.erase(0, static_cast<size_t>(sent));
    }
}

uint64 on_event(utp_callback_arguments* args)
{
    switch (args->callback_type)
    {
    case UTP_SENDTO:
        sendto(fd, args->buf, args->len, 0, args->address, args->address_len);
        break;
    case UTP_ON_ACCEPT:
        connection = args->socket;
        break;
    case UTP_ON_READ:
        pending.append(reinterpret_cast<char const*>(args->buf), args->len);
        utp_read_drained(args->socket);
        flush();
        break;
    case UTP_ON_STATE_CHANGE:
        if (args->state == UTP_STATE_CONNECT || args->state == UTP_STATE_WRITABLE)
        {
            flush();
        }
        else if (args->state == UTP_STATE_EOF)
        {
            fprintf(stderr, "eof\n");
            utp_close(args->socket);
            connection = nullptr;
        }
        else if (args->state == UTP_STATE_DESTROYING)
        {
            done = true;
        }
        break;
    case UTP_ON_ERROR:
        fprintf(stderr, "error: %s\n", utp_error_code_names[args->error_code]);
        exit(1);
    default:
        break;
    }
    return 0;
}

sockaddr_in loopback(int port)
{
    auto address = sockaddr_in{};
    address.sin_family = AF_INET;
    address.sin_port = htons(static_cast<uint16_t>(port));
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    return address;
}
} // namespace

int main(int argc, char** argv)
{
    fd = socket(AF_INET, SOCK_DGRAM, 0);
    auto own = loopback(0);
    socklen_t own_len = sizeof(own);
    if (bind(fd, reinterpret_cast<sockaddr*>(&own), sizeof(own)) != 0 ||
        getsockname(fd, reinterpret_cast<sockaddr*>(&own), &own_len) != 0)
    {
        perror("bind");
        return 1;
    }
    fcntl(fd, F_SETFL, O_NONBLOCK);
    printf("%d\n", ntohs(own.sin_port));
    fflush(stdout);

    auto* const context = utp_init(2);
    for (int const callback : { UTP_SENDTO, UTP_ON_ACCEPT, UTP_ON_READ, UTP_ON_STATE_CHANGE, UTP_ON_ERROR })
    {
        utp_set_callback(context, callback, &on_event);
    }
    if (argc == 3 && strcmp(argv[1], "connect") == 0)
    {
        pending = "hello";
        auto const peer = loopback(atoi(argv[2]));
        connection = utp_create_socket(context);
        utp_connect(connection, reinterpret_cast<sockaddr const*>(&peer), sizeof(peer));
    }

    while (!done)
    {
        auto wait = pollfd{ fd, POLLIN, 0 };
        poll(&wait, 1, 50);
        for (;;)
        {
            unsigned char buffer[8192];
            auto from = sockaddr_storage{};
            socklen_t from_len = sizeof(from);
            auto const len = recvfrom(fd, buffer, sizeof(buffer), 0, reinterpret_cast<sockaddr*>(&from), &from_len);
            if (len <= 0)
            {
                break;
            }
            utp_process_udp(context, buffer, static_cast<size_t>(len), reinterpret_cast<sockaddr*>(&from), from_len);
        }
        utp_issue_deferred_acks(context);
        utp_check_timeouts(context);
    }
    return 0;
}
