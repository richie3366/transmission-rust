// One DHT node, using the C library.
//
//   dht_node SPEED BOOTSTRAP_PORT INFO_HASH PEER_PORT
//
// Prints its port, then "found PORT" for each peer of INFO_HASH. It announces PEER_PORT unless
// that is zero. Its clock runs SPEED times faster than normal.
//
// The library refuses loopback addresses, so it is shown 10.0.0.1 instead of 127.0.0.1.

#include <arpa/inet.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <random>
#include <string>

extern "C"
{
#include <dht/dht.h>
}

namespace
{
int speed = 1;

in_addr_t constexpr Real = 0x7F000001;
in_addr_t constexpr Shown = 0x0A000001;

sockaddr_in address(in_addr_t ip, uint16_t port)
{
    auto result = sockaddr_in{};
    result.sin_family = AF_INET;
    result.sin_port = htons(port);
    result.sin_addr.s_addr = htonl(ip);
    return result;
}

void on_event(void* /*closure*/, int event, unsigned char const* /*info_hash*/, void const* data, size_t len)
{
    if (event != DHT_EVENT_VALUES)
    {
        return;
    }
    auto const* const bytes = static_cast<unsigned char const*>(data);
    for (size_t i = 0; i + 6 <= len; i += 6)
    {
        printf("found %d\n", bytes[i + 4] * 256 + bytes[i + 5]);
    }
    fflush(stdout);
}
} // namespace

extern "C"
{
int dht_blacklisted(sockaddr const* /*sa*/, int /*salen*/)
{
    return 0;
}

void dht_hash(void* out, int out_len, void const* a, int a_len, void const* b, int b_len, void const* c, int c_len)
{
    // Only this program checks its own tokens, so any hash will do.
    auto const text = std::string(static_cast<char const*>(a), a_len) + std::string(static_cast<char const*>(b), b_len) +
        std::string(static_cast<char const*>(c), c_len);
    auto const hash = std::hash<std::string>{}(text);
    memset(out, 0, out_len);
    memcpy(out, &hash, std::min<size_t>(out_len, sizeof(hash)));
}

int dht_random_bytes(void* buf, size_t size)
{
    auto device = std::random_device{};
    for (size_t i = 0; i < size; ++i)
    {
        static_cast<unsigned char*>(buf)[i] = static_cast<unsigned char>(device());
    }
    return static_cast<int>(size);
}

int dht_sendto(int sockfd, void const* buf, int len, int /*flags*/, sockaddr const* to, int /*tolen*/)
{
    auto const real = address(Real, ntohs(reinterpret_cast<sockaddr_in const*>(to)->sin_port));
    return static_cast<int>(sendto(sockfd, buf, len, 0, reinterpret_cast<sockaddr const*>(&real), sizeof(real)));
}

// Replaces the system's function, which the library calls.
int gettimeofday(timeval* tv, void* /*tz*/)
{
    static auto const start = std::chrono::steady_clock::now();
    auto const elapsed = std::chrono::steady_clock::now() - start;
    auto const ms = std::chrono::duration_cast<std::chrono::milliseconds>(elapsed).count() * speed;
    tv->tv_sec = 1700000000 + ms / 1000;
    tv->tv_usec = static_cast<decltype(tv->tv_usec)>(ms % 1000 * 1000);
    return 0;
}
}

int main(int argc, char** argv)
{
    if (argc != 5 || strlen(argv[3]) != 20)
    {
        return 1;
    }
    speed = atoi(argv[1]);
    auto const* const info_hash = reinterpret_cast<unsigned char const*>(argv[3]);
    auto const peer_port = atoi(argv[4]);

    auto const fd = socket(AF_INET, SOCK_DGRAM, 0);
    auto own = address(Real, 0);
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

    srandom(std::random_device{}());
    if (getenv("DHT_DEBUG") != nullptr)
    {
        dht_debug = stderr;
    }
    unsigned char id[20];
    dht_random_bytes(id, sizeof(id));
    dht_init(fd, -1, id, nullptr);
    if (auto const port = atoi(argv[2]); port != 0)
    {
        auto const node = address(Shown, static_cast<uint16_t>(port));
        dht_ping_node(reinterpret_cast<sockaddr const*>(&node), sizeof(node));
    }

    auto searched_at = time_t{};
    auto wake_at = time_t{};
    for (;;)
    {
        auto wait = pollfd{ fd, POLLIN, 0 };
        poll(&wait, 1, 10);

        auto now = timeval{};
        gettimeofday(&now, nullptr);
        auto tosleep = time_t{};
        for (;;)
        {
            char buffer[4096];
            auto from = sockaddr_in{};
            socklen_t from_len = sizeof(from);
            auto const len = recvfrom(fd, buffer, sizeof(buffer) - 1, 0, reinterpret_cast<sockaddr*>(&from), &from_len);
            if (len <= 0)
            {
                break;
            }
            buffer[len] = '\0';
            from.sin_addr.s_addr = htonl(Shown);
            dht_periodic(buffer, len, reinterpret_cast<sockaddr*>(&from), sizeof(from), &tosleep, on_event, nullptr);
            wake_at = now.tv_sec + tosleep;
        }
        if (now.tv_sec >= wake_at)
        {
            dht_periodic(nullptr, 0, nullptr, 0, &tosleep, on_event, nullptr);
            wake_at = now.tv_sec + tosleep;
        }
        if (now.tv_sec >= searched_at + 60)
        {
            searched_at = now.tv_sec;
            dht_search(info_hash, peer_port, AF_INET, on_event, nullptr);
        }
    }
}
