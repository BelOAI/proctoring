#include <pipewire/stream.h>

int main(void) {
    struct pw_buffer buffer = {0};
    return (int) buffer.requested;
}
