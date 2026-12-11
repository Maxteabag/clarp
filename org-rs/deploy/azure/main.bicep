// Optional private Linux substrate. Deploy the same Compose or Terraform workload
// after mounting the retained data disk. No secrets or cloud credentials in user data.
targetScope = 'resourceGroup'

@description('Short deployment name, unique within the resource group.')
@minLength(1)
@maxLength(40)
param name string

@description('Existing private subnet resource ID. Supply outbound connectivity for image pulls.')
param subnetId string

@description('Existing network security group ID limiting management and ingress to trusted networks.')
param networkSecurityGroupId string

@description('A compatible, approved Gen2 Linux gallery image version with a container runtime.')
param imageVersionId string

@description('Existing, unattached managed data disk ID for the Docker data root. Retained on VM deletion.')
param dataDiskId string

@description('Public SSH key for the operations user.')
param adminPublicKey string

param location string = resourceGroup().location
param vmSize string = 'Standard_D2s_v5'

@description('Local operations user configured for SSH key access.')
param operatorName string

resource network 'Microsoft.Network/networkInterfaces@2024-05-01' = {
  name: '${name}-nic'
  location: location
  properties: {
    enableIPForwarding: false
    networkSecurityGroup: {
      id: networkSecurityGroupId
    }
    ipConfigurations: [
      {
        name: 'private'
        properties: {
          privateIPAllocationMethod: 'Dynamic'
          subnet: {
            id: subnetId
          }
        }
      }
    ]
  }
}

resource machine 'Microsoft.Compute/virtualMachines@2024-07-01' = {
  name: name
  location: location
  properties: {
    hardwareProfile: {
      vmSize: vmSize
    }
    storageProfile: {
      imageReference: {
        id: imageVersionId
      }
      osDisk: {
        createOption: 'FromImage'
        deleteOption: 'Delete'
        managedDisk: {
          storageAccountType: 'Premium_LRS'
        }
      }
      dataDisks: [
        {
          lun: 0
          createOption: 'Attach'
          deleteOption: 'Detach'
          caching: 'None'
          managedDisk: {
            id: dataDiskId
          }
        }
      ]
    }
    osProfile: {
      computerName: name
      adminUsername: operatorName
      linuxConfiguration: {
        disablePasswordAuthentication: true
        ssh: {
          publicKeys: [
            {
              path: '/home/${operatorName}/.ssh/authorized_keys'
              keyData: adminPublicKey
            }
          ]
        }
      }
    }
    securityProfile: {
      securityType: 'TrustedLaunch'
      uefiSettings: {
        secureBootEnabled: true
        vTpmEnabled: true
      }
    }
    networkProfile: {
      networkInterfaces: [
        {
          id: network.id
          properties: {
            deleteOption: 'Delete'
          }
        }
      ]
    }
  }
}

output machineId string = machine.id
