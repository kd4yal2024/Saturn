/* Use the production selector. The rest of the DMA thread is omitted at link time. */
#include "../OutDDCIQ.c"
#include <assert.h>

int main(void)
{
    for(uint32_t Depth = 0; Depth <= 16384U; ++Depth)
    {
        uint32_t Bytes = GetDDCReadBytes(Depth);
        assert(Bytes <= Depth * 8U);
        assert(Bytes == (Depth < 512U ? 0U :
                         Depth <= 1024U ? 4096U :
                         Depth <= 2048U ? 8192U :
                         Depth <= 4096U ? 16384U : 32768U));
    }
    /* After each burst, accept a base read as soon as it fits. */
    const uint32_t Bursts[] = {1050U, 2100U, 4200U};
    for(unsigned int I = 0; I < 3U; ++I)
    {
        assert(GetDDCReadBytes(Bursts[I]) == (8192U << I));
        assert(GetDDCReadBytes(600U) == 4096U);
        assert(GetDDCReadBytes(511U) == 0U);
        assert(GetDDCReadBytes(512U) == 4096U);
    }
    puts("DDC FIFO thresholds and recovery after 8/16/32 KiB reads passed");
    return 0;
}
