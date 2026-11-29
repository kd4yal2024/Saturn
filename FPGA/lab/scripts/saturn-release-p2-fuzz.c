#include <assert.h>

#include "protocol2_command.h"

int LLVMFuzzerTestOneInput(const uint8_t *packet, size_t size)
{
    TP2GeneralCommand general;
    TP2DDCSpecificCommand ddc;
    TP2DUCSpecificCommand duc;
    TP2HighPriorityCommand high_priority;

    if (P2DecodeGeneralCommand(packet, size, &general))
        assert(size == P2_GENERAL_PACKET_SIZE && packet[4] == 0);
    if (P2DecodeDDCSpecificCommand(packet, size, &ddc))
        assert(size == P2_DDC_SPECIFIC_PACKET_SIZE && ddc.ADCCount <= P2_SATURN_ADC_COUNT);
    if (P2DecodeDUCSpecificCommand(packet, size, &duc))
        assert(size == P2_DUC_SPECIFIC_PACKET_SIZE && duc.DACCount <= P2_SATURN_DAC_COUNT);
    if (P2DecodeHighPriorityCommand(packet, size, &high_priority))
        assert(size == P2_HIGH_PRIORITY_PACKET_SIZE);

    return 0;
}
